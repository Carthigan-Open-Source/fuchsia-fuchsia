# Adding Ecosystem Generators, Pipeline Stages & Renderers

This guide covers code-level extensions to `//tools/check-licenses`. Read
[`docs/architecture.md`](../architecture.md) and
[`pipeline/README.md`](../../pipeline/README.md) first to preserve stage
boundaries and dependency direction.

## 1. Adding an Ecosystem Metadata Generator (`readme/`)

When a third-party ecosystem uses a standard package manifest (such as
`Cargo.toml`, `go.mod`, or `pubspec.yaml`) and lacks in-place `README.fuchsia`
files, `readme/` can synthesize fallback `Readme` structs during Stage 2
(`boundary`):

1.  **Add the parser in `readme/<ecosystem>.go`** (matching `rust.go`,
    `dart.go`, and `golib.go`) plus focused unit tests in
    `readme/<ecosystem>_test.go`. Register both in [`BUILD.bazel`](../../BUILD.bazel)
    under `readme` and `readme_test`.
2.  **Reuse `//tools/readme_fuchsia` types**: Populate canonical `Readme` fields
    (`Name`, `URL`, `Version`, `Licenses`, `LicenseFiles`, `Location`) rather
    than inventing a parallel struct.
3.  **Wire dispatch**:
    -   Update `ParseAnyMetadata` in `readme/parser.go` to dispatch on the new
        manifest basename.
    -   Update boundary recognition in `stages/boundary/boundary.go` and
        `IsManifestSubpackage` in `readme/locator.go` (respecting
        `third_party/` / `vendor/` gating and non-package dir filtering such as
        `example(s)`, `test(s)`, `doc(s)`).
    -   Update fast-mode manifest retention in `stages/prune/prune.go` so
        `project check -fast` preserves the manifest file.
    -   Update `FindProjectBasename` in `config/allowlist.go` if the manifest
        should supply the default JSON basename for `allowlist add` /
        `policy add`.
4.  **Avoid unnecessary third-party parsers**: Prefer the Go standard library or
    existing `third_party/golibs` parsers before adding a new module.

## 2. Adding a Validation Policy Check (`stages/validate/`)

1.  Define the check name constant and `RuleMetadata` entry in
    `stages/validate/config.go` (and add to `validPolicyChecks` if it should be
    exemptible via `fx check-licenses policy add`).
2.  If `config/types.go` exposes a legacy alias, keep it aligned.
3.  Emit `pipeline.ComplianceError` from `stages/validate/validate.go` with
    accurate 1-indexed `StartLine` / `EndLine`, actionable remediation text, and
    optional `Replacements` when an unambiguous auto-fix exists.
4.  Add unit tests in `stages/validate/validate_test.go` (and update
    `stages/report/fixer.go` or `policy_renderer.go` if `fix` should remediate
    it).
5.  Update [`docs/users/cli.md`](../users/cli.md),
    [`docs/users/overview.md`](../users/overview.md), and
    [`docs/extending/patterns_and_policies.md`](patterns_and_policies.md).

## 3. Adding a Report Renderer (`stages/report/`)

All Stage 6 outputs implement `pipeline.Renderer`:

-   Add `<name>.go` and `<name>_test.go` under `stages/report/`, registering
    both in [`BUILD.bazel`](../../BUILD.bazel).
-   Keep renderers pure with respect to injected output paths / writers so unit
    tests run hermetically in `t.TempDir()`.
-   Compose the renderer in `cmd/` using `pipeline.MultiRenderer`. Remember that
    `MultiRenderer` runs every renderer in sequence and returns the **first**
    non-nil error.
-   For dry-run or verification renderers, call
    `readme.UpdateWithClassifiedFilesDryRun` so file writes remain disabled.

## 4. Modifying Pipeline Stage Contracts (`pipeline/`)

-   Keep `pipeline.Orchestrator` strictly ordered (`Discoverer` -> `Grouper` ->
    `Pruner` -> `Classifier` -> `Validator` -> `Renderer`).
-   Any change to shared data types (`Project`, `ClassifiedFile`,
    `ComplianceError`) must preserve the `golden_tree_test.go` end-to-end tests
    in `pipeline/`.
-   If changing `Finding` JSON fields in `stages/report/findings.go`, verify
    `//scripts/shac/check_licenses.star` stays compatible.

## 5. Adding or Modifying CLI Subcommands (`cmd/`)

-   Export the `*Command` struct in `package main` implementing
    `subcommands.Command` (`Name`, `Synopsis`, `Usage`, `SetFlags`, `Execute`).
-   Register it in `cmd/main.go` (and add its name to `knownCommands` so the
    default `validate` fallback does not hijack it), or inside its parent
    command's `Execute()`.
-   Register the new command in `cmd/docs_contract_test.go` and document it in
    [`docs/users/cli.md`](../users/cli.md). `docs_contract_test` enforces that
    every command is documented and every documented flag exists on its live
    `flag.FlagSet`.
-   Update [`cmd/README.md`](../../cmd/README.md) with any structural changes.

## Verification

```bash
fx bazel test --config=host //tools/check-licenses/...
fx format-code
fx lint
fx lint-terms
```
