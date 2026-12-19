# `stages/` - Pipeline Stages Guide

`//tools/check-licenses/stages/` holds the six concrete pipeline stage
subpackages (`discover`, `boundary`, `prune`, `classify`, `validate`, `report`),
all declared as `go_library` targets in [`//tools/check-licenses/BUILD.bazel`](../BUILD.bazel)
(`stages_<name>`). See [`docs/architecture.md`](../docs/architecture.md) for how
`pipeline.Orchestrator` connects them.

## Package Structure & Dependencies

All six packages depend on `//tools/check-licenses:pipeline`. Stages 1-5 never
import `config` or `cmd`.

-   **`discover/` (`stages_discover`)**: `config.go`, `discover.go`,
    `discover_test.go`. Depends on `pipeline`, `metrics`.
-   **`boundary/` (`stages_boundary`)**: `config.go`, `boundary.go`,
    `boundary_test.go`. Depends on `pipeline`, `readme`.
-   **`prune/` (`stages_prune`)**: `prune.go`, `prune_test.go`. Depends on
    `pipeline`, `metrics`.
-   **`classify/` (`stages_classify`)**: `config.go`, `classify.go`,
    `notice.go`, `classify_test.go`, `notice_test.go`. Depends on `pipeline`,
    `metrics`, and `github.com/google/licenseclassifier/v2`.
-   **`validate/` (`stages_validate`)**: `config.go`, `validate.go`,
    `copyright.go`, `validate_test.go`. Depends on `pipeline`, `metrics`.
-   **`report/` (`stages_report`)**: Renderer implementations plus unit tests. Depends
    on `pipeline`, `config`, `readme`, `stages_validate`, and `metrics`.

## Component Internals & Concerns

### 1. `discover/`
-   Single-goroutine `filepath.WalkDir` (does not follow directory symlinks;
    skips broken symlinks). Emits symlinks to regular files so CIPD prebuilt
    `LICENSE` / `README.fuchsia` symlinks are inspected.
-   Always skips dot-prefixed hidden entries (except `.` and `..`), plus
    configured `SkipAnywhere` basenames and `SkipPaths` repo-relative prefixes.

### 2. `boundary/`
-   Buffers all non-directory `RawPath`s, applies `OutOfTreeReadmes` (taking
    precedence over physical `README.fuchsia`), suppresses manifest-only
    boundaries beneath an ancestor `README.fuchsia` inside the same barrier,
    and falls back to `tools/check-licenses/assets/readmes/README.fuchsia` at
    the checkout root.
-   Stops project inheritance at `BarrierPaths` (except container entries in
    `BarrierExceptions`). Parses metadata via `readme.ParseAnyMetadata`
    (ignoring `..` or absolute `License File` paths) and tags
    `GeneratedNoticeFiles` with `LicenseParser = "Fuchsia"`.
-   Emits `Project`s sorted by `RootPath`. Exposes synchronous boundary helpers
    (`IsBarrier`, `IsBarrierException`, `IsBarrierChild`, `FindProjectReadme`,
    `ResolveProjectRoot`, `BelongsToProject`) reused by `cmd/`.

### 3. `prune/`
-   When `TargetFiles` is set, keeps only projects intersecting targeted paths.
-   When `FilesInReadmeOnly` (fast mode) is set, drops non-target source files
    while preserving license files, non-license files, and metadata manifests.
-   When `ValidFiles` (GN target graph) is set, keeps projects with at least
    one retained file in `ValidFiles`.

### 4. `classify/`
-   Runs `runtime.NumCPU()` worker goroutines wrapping
    `google/licenseclassifier/v2` (default threshold `0.8`).
-   Skips classification (emitting empty `Matches`) for `IsNonLicense` files
    and non-matching `TargetExtensions` unless `IsLicenseFile` is set or
    `IsLicenseFilename` matches (case-insensitive substring `LICENSE`,
    `NOTICE`, or `COPYING`, excluding Android `MODULE_LICENSE_*` markers and
    known non-license data/config/build/code/binary extensions, while still
    preserving `.spdx.json`). Files whose extension is in `TargetExtensions`
    skip `IsLicenseFilename` so source and script files are classified for
    headers without being forced into `IsLicenseFile = true`.
-   Reads license files in full; scans up to 150 leading comment lines for
    source files, decoding invalid UTF-8 as Windows-1252 (`forceUTF8`).
-   `notice.go` chunks multi-license notice files (`Single License`, auto
    `Fuchsia` for `NOTICE.fuchsia`, `Delimiter: <str>`, `Android`, `Chromium`,
    `Flutter`, `Fuchsia`, `Google`, `OneDelimiter`) and deduplicates chunks in
    order. Filters `_`-prefixed `MatchType`s and expands `StartLine` backwards
    to include adjacent copyright lines while trimming unrelated prose.

### 5. `validate/`
-   Defines check constants and `validPolicyChecks` in `config.go`:
    -   `AllLicenseTextsMustBeRecognized` (file-scoped)
    -   `AllLicenseTypesMustBeRecognized` (registered in `validPolicyChecks`,
        currently not emitted by `validate.go`)
    -   `AllFuchsiaAuthorSourceFilesMustHaveCopyrightHeaders` (file-scoped;
        skips empty `__init__.py`; attaches full-file replacement)
    -   `AllProjectsMustHaveALicense` (project-scoped)
    -   `AllProjectsMustHaveAReadme` (project-scoped)
    -   Plus `AllLicensePatternUsagesMustBeApproved` (checks non-default
        approved `MatchType`s against `AllowedLicenses`) and
        `ReadmeFuchsiaNeedsUpdate`.
-   `copyright.go` inspects the first 8192 bytes (treating empty files as
    valid) against `copyrightRegex`. `CommentPrefixes` maps supported lowercase
    extensions (including `.s`, matching both `.s` and `.S`). Preserves `#!`
    shebangs and line endings.

### 6. `report/`
-   **`notice.go` (`NoticeRenderer`)**: Writes SHA-256-deduplicated
    `<outDir>/NOTICE.txt` sorted by hash.
-   **`spdx.go` (`SpdxRenderer`)**: Writes minimal `<outDir>/SPDX.json` with
    `LicenseRef-<sha256>` extracted licensing entries.
-   **`findings.go` (`FindingsReporter`)**: Writes JSON `Finding` array for
    SHAC (`filepath`, `line`, `end_line`, `level`, `message`, `check_name`,
    `replacements`) with `DeduplicateFindings`.
-   **`console_errors.go` (`ConsoleErrorReporter`)**: Groups errors by
    `[CheckName] Issue` on stderr and returns a summary error.
-   **`metrics_printer.go`**: `SummaryMetricsPrinter` (stdout summary for
    `project update`) and `MetricsRenderer` (logs deduplicated per-check error
    and allowlist totals and writes `<outDir>/metrics.json`).
-   **`fixer.go` (`FixerRenderer`)**: Applies remediations for `fix` using a
    placeholder `TODO` bug string (does not handle `PolicyNoReadme`).
-   **`allowlist_renderer.go` & `policy_renderer.go`**: Standalone renderers
    covered by unit tests (not wired into `cmd/`).
-   **`readme_writer.go` (`ReadmeWriter`)**: Writes updated `README.fuchsia`
    and `NOTICE.fuchsia` (or prints README to stdout).
-   **`readme_verifier.go` (`ReadmeVerifier`)**: Used by `generate
    -verify_readmes`; runs `UpdateWithClassifiedFilesDryRun` so no files are
    written during verification.
-   **`target_verifier.go` (`TargetComplianceVerifier`)**: Used by `project
    check`; performs dry-run update and emits `UndeclaredLicense`,
    `ReadmeDeclarationOutOfDate`, and `NoticeFileOutOfDate`.

## Which Concerns Live Here vs. Elsewhere

-   **Per-stage transformation logic lives in its respective subdirectory**.
-   **Channel wiring and stage ordering live in `pipeline/orchestrator.go`**;
    CLI option selection lives in `cmd/`.

## Testing

```bash
fx bazel test --config=host //tools/check-licenses:stages_discover_test \
  //tools/check-licenses:stages_boundary_test \
  //tools/check-licenses:stages_prune_test \
  //tools/check-licenses:stages_classify_test \
  //tools/check-licenses:stages_validate_test \
  //tools/check-licenses:stages_report_test
```
