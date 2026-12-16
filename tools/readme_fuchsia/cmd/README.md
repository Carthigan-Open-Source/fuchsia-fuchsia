# `cmd/` - `readme_fuchsia` CLI Binary Guide

`//tools/readme_fuchsia/cmd` (`package main`) implements the standalone
`readme_fuchsia` host binary invoked directly by SHAC and via
`fx readme_fuchsia`. See [`docs/architecture.md`](../docs/architecture.md) for
overall system placement and [`docs/users/cli.md`](../docs/users/cli.md) for
end-user usage.

## Package Structure & Dependencies

`cmd/` depends only on the root `readme_fuchsia` library
(`go.fuchsia.dev/fuchsia/tools/readme_fuchsia`) and the Go standard library.

-   **`main.go`**: Entrypoint (`main`), `options` (`programName`, `stdout`,
    `stderr`, `fuchsiaDir`), `commandSpec` / `commandSpecs()`, exit-code
    constants (`exitOK = 0`, `exitError = 1`, `exitUsage = 2`), `execute`, and
    `//`-prefixed path resolution (`resolveReadmePath`).
-   **`validate_cmd.go`**: Implements `validate` (`--project-root`,
    `--allow-missing-license`, `--findings-file` / `--findings_file`) and
    indented JSON findings output (`writeFindingsFile`).
-   **`format_cmd.go`**: Implements `format` (`--stdout` vs. in-place rewrite).
-   **`fields_cmd.go`**: Implements `get`, `set`, and `add` (`--block`) plus
    shared multi-block lookup and creation (`selectBlock`).
-   **`main_test.go`**: Behavioral tests exercising every subcommand, exit
    code, `--findings_file` JSON output, `--block` selection, `//` path
    resolution, and policy-exception validation via injectable buffers without
    mutating global stdio.
-   **`docs_contract_test.go`**: Host contract tests verifying
    `README.fuchsia.template` parity with `Readme`, Markdown table and
    `AGENTS.md` Documentation Index invariants, and live CLI command/flag
    accuracy against `commandSpecs()`.

## Component Internals & Concerns

-   **No `os.Exit` or global stdio inside command logic**: `main()` is the sole
    caller of `os.Exit`. Every subcommand uses `flag.ContinueOnError`, writes
    to `options.stdout` / `options.stderr`, and returns typed errors. `execute`
    maps internal usage errors to `exitUsage` (`2`), explicit help requests to
    `exitOK` (`0`), and parse/validation/I/O failures to `exitError` (`1`).
-   **SHAC JSON findings wire contract**: When `--findings-file` (or
    `--findings_file`) is provided to `validate`, `writeFindingsFile` writes a
    JSON array of `readme_fuchsia.Finding` objects (`code`, `filepath`, `line`,
    `end_line`, `col`, `end_col`, `level`, `message`, `replacements`) consumed
    by `//scripts/shac/readme_fuchsia.star`. Validation failures exit with code
    `1`, which SHAC treats as a normal findings-bearing exit code.
-   **Introspectable command table (`commandSpecs`)**: Each command entry pairs
    its single-source usage string (used by `printUsage` and argument-count
    errors) with live flag names extracted from `*flag.FlagSet` via
    `FlagSet.VisitAll` so CLI tests and documentation tests stay coupled to the
    real CLI surface.

## Which Concerns Live Here vs. Elsewhere

-   **Flag parsing, exit codes, and file/stdout I/O live here**: `cmd/` owns
    CLI argument validation, `//` path expansion, multi-block targeting, and
    writing formatted files or JSON findings to disk.
-   **Schema, parsing, validation, and formatting live in `readme_fuchsia`**:
    `cmd/` delegates all file syntax, schema validation, and canonical
    formatting to the root library package (`go.fuchsia.dev/fuchsia/tools/readme_fuchsia`)
    so `//tools/check-licenses` and the standalone CLI share identical rules.

## Testing

```bash
fx bazel test --config=host //tools/readme_fuchsia:main_test
fx bazel test --config=host //tools/readme_fuchsia:docs_contract_test
```
