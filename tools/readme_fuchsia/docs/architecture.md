# `readme_fuchsia` System Architecture & Package Guide

`//tools/readme_fuchsia` implements Fuchsia's standalone Go library and host CLI
for parsing, validating, mutating, and formatting `README.fuchsia` files. For
canonical domain definitions (`Metadata File`, `Project Block`, `Directive`,
`Alias`, `Unknown Field`, `Finding`, `Virtual README`, `Project Root`), see
[Ontology & Conceptual Model](ontology.md).

## 1. System Overview & Dependency Boundaries

`readme_fuchsia` sits at the base of Fuchsia's third-party metadata toolchain.
All consumers depend inward on `//tools/readme_fuchsia`; `readme_fuchsia` itself
depends only on the Go standard library.

-   **Directed package and integration dependencies**:
    -   `//tools/readme_fuchsia:readme_fuchsia_lib` (`package readme_fuchsia`):
        Go standard library only. Visible solely to
        `//tools/check-licenses:__pkg__` and package-local targets.
    -   `//tools/readme_fuchsia:main` (`package main` under `cmd/`, see
        [`cmd/README.md`](../cmd/README.md)) and
        `//tools/readme_fuchsia:readme_fuchsia_bin`: Depends on
        `:readme_fuchsia_lib` and Go stdlib.
    -   `//tools/readme_fuchsia:readme_fuchsia` (`BUILD.gn` `bazel_host_tool`):
        Exposes `:readme_fuchsia_bin` as an installed host tool for GN and
        `fx`.
    -   `//tools/devshell/contrib/readme_fuchsia`: Thin bash wrapper executing
        `$(get_host_tools_dir)/readme_fuchsia` via `fx readme_fuchsia`.
    -   `//bundles/buildbot/static_checks`: Buildbot host-tool bundle including
        `//tools/readme_fuchsia` so the compiled binary is available to SHAC in
        presubmit.
    -   `//scripts/shac/readme_fuchsia.star` (registered in
        `//scripts/shac/main.star`): SHAC presubmit check
        (`readme_fuchsia_required_fields`) filtering affected `README.fuchsia`
        files against `assets/allowlist.json` and invoking
        `readme_fuchsia validate -findings_file <tmp> <file>`.
    -   `//scripts/shac/third_party_readme.star`: Companion SHAC check
        (`third_party_readme_update`) requiring `README.fuchsia` updates
        alongside `third_party/**` edits so `Revision` stays fresh, delegating
        field validation to `readme_fuchsia_required_fields`.
    -   `//tools/check-licenses/readme`: Imports
        `go.fuchsia.dev/fuchsia/tools/readme_fuchsia` as a library, aliasing
        `Readme` and `UnknownField` and layering repository-wide discovery,
        policy config lookup, and language-specific generators on top.
    -   `//build/licenses/python/readme_fuchsia.py`: Independent Python parser
        used during GN SPDX generation (`Name` and repeated single-path
        `License File` lines). Keep canonical formatting compatible with it
        when changing file syntax.
-   **Zero external Go dependencies**: Neither the library nor the CLI imports
    third-party Go modules, keeping host builds fast and hermetic.

## 2. Package Structure & File Inventory

-   **`types.go`**: Defines `LineSpan`, `FindingCode`, `Finding` (implementing
    `error` with typed `Code` and JSON tags matching SHAC's finding schema),
    `Readme` (the authoritative reflection-tagged schema struct), and
    `UnknownField`.
-   **`parser.go`**: Builds the package-level `directiveMap` at `init()` from
    `Readme`'s struct tags, implements `Parse([]byte)` and `ParseFile(path)`,
    splits multi-block files on `dependencyDivider`, tracks 1-indexed `Spans`,
    skips legacy ignored keys (`License Type`, `License File URL`,
    `License Reference`, `Non-License File Explanation`, `Notes`,
    `Source File`), captures unrecognized directives into `UnknownFields`, and
    canonically deduplicates and sorts slice directives.
-   **`formatter.go`**: Implements `Format([]*Readme)` and `formatSingle`,
    iterating `Readme` fields via reflection in exact struct-definition order,
    printing `License` comma-separated on one line and other list directives
    (`License File`, `Generated Notice File`, `Non-License File`) as repeated
    lines, indenting multiline values by two spaces, preserving `UnknownFields`,
    and joining multiple blocks with `dependencyDivider`.
-   **`fields.go`**: Implements dynamic field accessors on `*Readme`
    (`GetField`, `SetField`, `AddField`) supporting canonical keys, aliases,
    comma-separated slice splitting/sorting/deduplication, multiline
    concatenation, and unknown-field fallback.
-   **`validate.go`**: Implements `ValidateOptions`,
    `ValidateWithOptions(readmes, opts)`, `Validate(projectRoot, readmes)`,
    `ResolveProjectRoot(projectRoot, readmePath)`, and
    `FindFuchsiaDir(paths...)`. Checks unknown fields, optional `First Party`
    (`yes` or `no`, with `yes` exempting third-party required fields), required
    fields (`Name`, `URL`+`Revision` or `CPEPrefix`+`Version`,
    `Security Critical`, `License`, `License File`, sub-project `Location`),
    missing-license policy exceptions (via injected
    `HasMissingLicenseException` or default checkout lookup), and on-disk
    existence of referenced license, non-license, and generated notice files,
    tagging every `Finding` with a typed `FindingCode`.
-   **`cmd/`** ([`cmd/README.md`](../cmd/README.md)): Standalone CLI binary
    package split by command (`main.go`, `validate_cmd.go`, `format_cmd.go`,
    `fields_cmd.go`) over injectable `options` (`stdout`, `stderr`,
    `fuchsiaDir`), `//`-prefixed path resolution, `--block` selection/creation,
    `commandSpecs()` introspection, and `--findings-file` JSON output.
-   **`assets/allowlist.json`**: Public SHAC exclusion list (`ignored_prefixes`
    and `ignored_files`) read by `//scripts/shac/readme_fuchsia.star`.
-   **`README.fuchsia.template`**: Annotated starter template for authors
    creating new `README.fuchsia` files.
-   **`BUILD.bazel` & `BUILD.gn`**: Bazel definitions (`readme_fuchsia_lib`,
    `main`, `readme_fuchsia_bin`, `readme_fuchsia_test`, `main_test`, and
    `docs_contract_test`) plus the GN `bazel_host_tool` bridge. Host test
    targets are package-private and discovered automatically by
    `//tools:bazel_tests` (`//tools/...`).

## 3. Reflection-Driven Schema Mechanics

The parser, dynamic field accessors, and formatter are driven by Go reflection
over `Readme` in [`types.go`](../types.go). Most scalar and multiline directives
can be added or removed in `types.go` without editing `parser.go`, `fields.go`,
or `formatter.go`.

-   **When edits outside `types.go` are still required**:
    -   `formatter.go` directly references `Licenses`, `LicenseFiles`,
        `GeneratedNoticeFiles`, and `NonLicenseFiles` (for inserting the blank
        line before the license block) and special-cases `"License"` for
        single-line comma-separated output. Adding a new license-group or
        comma-separated list directive, or renaming/removing those fields,
        requires updating `formatter.go`.
    -   `validate.go` must be updated if the directive is required, has allowed
        values, or references files on disk.
    -   `README.fuchsia.template` must stay in exact lockstep with the canonical
        directive order in `types.go`.
-   **Struct field order defines canonical output order**: `formatter.go`
    iterates fields in exact declaration order. To place a new directive below
    `Security Critical`, declare its struct field directly below
    `SecurityCritical` in `types.go`.
-   **Struct tags**:
    -   `readme:"<Canonical>[,<Alias>...]"`: Comma-separated directive names
        accepted on input; the **first** entry is the canonical key emitted by
        `Format`.
    -   `readme:"-"`: Excluded from reflection (used for internal metadata such
        as `FilePath`, `BlockIndex`, `BlockSpan`, `Spans`, and `UnknownFields`).
    -   `multiline:"true"`: Allows values to span multiple lines; `Parse`
        collects indented continuation lines (stripping up to 2 leading spaces)
        and `Format` writes the key on its own line followed by 2-space-indented
        content.
    -   `separator:","`: Applied to `[]string` slice directives; splits values
        on commas, trims items, deduplicates, and sorts lexicographically.
-   **Slice formatting convention**: `License` prints as a single
    comma-separated line (`License: Apache-2.0, MIT`), whereas file-path list
    directives (`License File`, `Generated Notice File`, `Non-License File`)
    print one repeated `Key: <path>` line per entry.
-   **Unrecognized directives**: Captured in `UnknownFields` during parsing and
    re-emitted by `Format` so formatting never silently discards data, while
    `Validate` emits an error finding for every entry in `UnknownFields`.

## 4. Cross-Cutting Flows

### 4.1 Presubmit, Static-Checks & SHAC Integration

1.  `//bundles/buildbot/static_checks/BUILD.gn` builds `//tools/readme_fuchsia`
    as a host tool for presubmit static-checks builders.
2.  `//scripts/shac/main.star` registers two complementary checks:
    -   `third_party_readme_update` (`//scripts/shac/third_party_readme.star`)
        ensures changes under `third_party/**` (excluding
        `third_party/rust_crates/**`) also update their enclosing
        `README.fuchsia` (unless waived via `Skip-Readme-Check: <reason>`),
        keeping `Revision` current for freshness tracking.
    -   `readme_fuchsia_required_fields` (`//scripts/shac/readme_fuchsia.star`)
        collects affected `README.fuchsia` files, filters out paths matching
        `assets/allowlist.json`, and executes
        `readme_fuchsia validate -findings_file <tempfile> <file>`.
3.  `cmd/validate_cmd.go` runs `ParseFile` -> `ValidateWithOptions` and
    serializes all returned `Finding` values as a JSON array to `<tempfile>`.
4.  SHAC decodes each `Finding` (`code`, `filepath`, `line`, `end_line`, `col`,
    `end_col`, `level`, `message`, `replacements`) and emits inline Gerrit
    findings with optional auto-fix suggestions.

### 4.2 Downstream Metadata Consumers

Validated `README.fuchsia` directives feed external consumers beyond
`//tools/check-licenses`:

-   **Security reviews & vulnerability scanning**: `URL` + `Revision` or
    `CPEPrefix` + `Version` enable upstream CVE/NVD scanning, and
    `Security Critical` (`yes`/`no`) informs security impact assessment.
-   **Third-party freshness dashboard**: Reads `Revision` (and optional
    `Version` for release-based comparison) to monitor upstream drift.
-   **GN SPDX generation (`//build/licenses/python/readme_fuchsia.py`)**:
    Independently parses `Name:` and repeated single-path `License File:`
    entries, which is why `formatter.go` prints each `License File` on its own
    line rather than comma-separated.

### 4.3 Virtual README & Project Root Resolution

-   When `projectRoot` is empty, `ResolveProjectRoot` checks whether
    `readmePath` contains `tools/check-licenses/assets/readmes/`. If so, it
    maps the suffix onto `<FUCHSIA_DIR>/<logical-path>` (locating `FUCHSIA_DIR`
    from the environment or by walking upward to `tools/check-licenses/config.json`).
-   For `License File` and `Non-License File`, paths resolve relative to the
    block's physical `Project Root` (`<root>/<Location>` for sub-project
    blocks).
-   For `Generated Notice File`, paths resolve relative to the directory
    containing `README.fuchsia` itself (plus `Location` when present on disk)
    so generated notices can live alongside Virtual READMEs.

### 4.4 Missing-License Policy Exceptions

-   `ValidateWithOptions` evaluates missing `License` / `License File`
    exemptions on non-first-party blocks through `ValidateOptions`:
    -   `AllowMissingLicense: true` suppresses `FindingCodeMissingLicense` and
        `FindingCodeMissingLicenseFile` for all blocks.
    -   When `HasMissingLicenseException` is provided (for example by
        `//tools/check-licenses/readme`, which queries its assembled config),
        validation delegates per-block checks to that callback without scanning
        disk.
    -   When `HasMissingLicenseException` is `nil` (including via the
        `Validate(projectRoot, readmes)` wrapper and the standalone CLI),
        validation falls back to reading `AllProjectsMustHaveALicense` JSON
        files under
        `tools/check-licenses/assets/configs/policy_exceptions/AllProjectsMustHaveALicense/`
        (and any `vendor/*/tools/check-licenses/...` overlay) relative to
        `ValidateOptions.FuchsiaDir` or `FindFuchsiaDir`.
-   Exempt paths suppress missing-license findings; non-exempt paths emit
    actionable findings including the exact `fx check-licenses policy add`
    remediation command.

## 5. Which Concerns Live Here vs. Elsewhere

-   **`//tools/readme_fuchsia` owns**:
    -   `README.fuchsia` file syntax parsing and canonical formatting.
    -   Single-file schema validation, line-span tracking, and structured SHAC
        `Finding` serialization.
    -   Standalone CLI commands (`validate`, `format`, `get`, `set`, `add`).
    -   The public SHAC exclusion list (`assets/allowlist.json`).
-   **`//tools/check-licenses` owns**:
    -   Repository-wide project discovery, pruning, and boundary analysis.
    -   License text classification, notice collection, and SPDX generation.
    -   Policy exception management (`fx check-licenses policy add`) and
        ecosystem-specific `README.fuchsia` generation (`rust.go`, `dart.go`,
        `golib.go`).
-   **`//scripts/shac/readme_fuchsia.star` & `third_party_readme.star` own**:
    -   SCM affected-file discovery, `third_party/**` update enforcement
        (`Skip-Readme-Check:` handling), allowlist filtering, and SHAC finding
        emission (built via `//bundles/buildbot/static_checks`).
-   **`//build/licenses/python/readme_fuchsia.py` owns**:
    -   Lightweight Python parsing of `Name` and `License File` during GN SPDX
        collection.
-   **`//docs/development/source_code/third-party-metadata.md` owns**:
    -   Public Fuchsia contributor policy and prose documentation of directive
        meanings.

## 6. Testing

-   **Library unit tests (`readme_fuchsia_test`)**: `fields_test.go`,
    `formatter_test.go`, `parser_test.go`, `validate_test.go`.
-   **CLI tests (`main_test`)**: `cmd/main_test.go` (covering usage/help exit
    codes, `validate` success/failure messages, `--allow-missing-license`,
    `--findings_file` JSON output, `format` stdout/in-place modes,
    `set`/`add`/`get` single- and multi-block flows, `//` path resolution,
    policy-exception handling, and `commandSpecs()`).
-   **Contract tests (`docs_contract_test`)**: `cmd/docs_contract_test.go`
    (verifying `README.fuchsia.template` matches `Readme` struct order with
    zero unknown fields, all Markdown docs are indexed in `AGENTS.md` and free
    of Markdown tables, and every documented `fx readme_fuchsia` command and
    flag resolves against `commandSpecs()`).
-   **Test discovery**: All `host_go_test` targets are package-private and
    discovered automatically by `bazel_test_suite("bazel_tests")` in
    `//tools/BUILD.gn` (`tests = [ "//tools/..." ]`), which feeds
    `//tools:tests_no_e2e` and `//tools:tests`. Do not add rollup
    `test_suite()` targets.

Run all tests locally with:

```bash
fx bazel test --config=host //tools/readme_fuchsia/...
```

When `//tools:tests` (or `//tools:tests_no_e2e`) is included in your build graph,
these targets also appear in `tests.json` and can be run with `fx test --host`.
