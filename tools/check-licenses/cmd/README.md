# `cmd/` - `check-licenses` CLI Binary Guide

`//tools/check-licenses/cmd` (`package main`) implements the `check-licenses`
host binary (embedded into `//tools/check-licenses:check-licenses` and invoked
by SHAC and `fx check-licenses`). See
[`docs/architecture.md`](../docs/architecture.md) for system placement and
[`docs/users/cli.md`](../docs/users/cli.md) for end-user command documentation.

## Package Structure & Dependencies

`cmd/` depends on `config`, `pipeline`, `readme`, all six `stages/*` packages,
`metrics`, `util`, `//tools/lib/logger`, and `github.com/google/subcommands`.
Nothing in the repository imports `cmd/`.

-   **`main.go`**: Entrypoint registering top-level `subcommands.Command`
    implementations (`help`, `generate`, `validate`, `fix`, `classify`,
    `project`, `readme`, `copyright`, `policy`, `allowlist`) and applying the
    backward-compatibility fallback that prepends `validate` when the first
    non-flag argument is missing or not in `knownCommands`.
-   **`common.go`**: Shared path confinement (`ResolveAndValidatePath`),
    logging writers (`getLogWriters`), misplaced-flag command reconstruction
    (`ReconstructCommand`), and config-file update helper (`UpdateConfigFile`,
    note: duplicated in `config/allowlist.go`).
-   **Auditing & generation commands**: `validate.go` (`ValidateCommand`),
    `generate.go` (`GenerateCommand`), `fix.go` (`FixCommand`), `classify.go`
    (`ClassifyCommand`).
-   **Nested command groups**:
    -   `project.go` + `project_{check,info,list,update}.go` (`ProjectCommand`
        -> `check`, `info`, `list`, `update`).
    -   `readme.go` (`ReadmeCommand` -> `format`, `check`, `list`).
    -   `copyright.go` (`CopyrightCommand` -> `add`, `check`).
    -   `policy.go` (`PolicyCommand` -> `add`).
    -   `allowlist.go` (`AllowlistCommand` -> `add`).
-   **Tests**: `*_test.go` (`cmd_test`) plus `docs_contract_test.go`
    (`docs_contract_test`).

## Component Internals & Concerns

-   **Inline command registration**: Top-level commands are registered inside
    `main()`, and nested commands construct their own `flag.NewFlagSet` +
    `subcommands.NewCommander` inside the parent command's `Execute()`. All
    `*Command` structs are exported in `package main`, allowing
    `docs_contract_test.go` to inspect `Name()` and live `SetFlags(fs)` flags.
-   **Parent `-fuchsia_dir` scoping**: Only `project check` registers
    `-fuchsia_dir` on itself; all other nested subcommands inherit `fuchsia_dir`
    from their parent command (so `-fuchsia_dir` must precede the nested
    subcommand name).
-   **Exit codes**: Standard `subcommands.ExitStatus` (`0` success, `1`
    failure, `2` usage error), plus exit code `3` returned by `copyright check`
    on system, I/O, or path-resolution errors.
-   **Known CLI quirks**:
    -   `generate.go` accepts unused legacy flags (`-config_file`,
        `-licenses_out_dir`, `-gen_intermediate_file`, `-check_urls`,
        `-run_analysis`, `-v2`).
    -   `validate.go` currently leaves `report.NewReadmeVerifier` commented out.
    -   `readme check` performs schema/path validation rather than byte-level
        formatting checks.

## Which Concerns Live Here vs. Elsewhere

-   **CLI parsing, path validation, logging setup, and stage wiring live here**:
    `cmd/` maps flags/args to `config.Builder`, selects the stages and
    `pipeline.Renderer` stack, and translates results into exit codes.
-   **Compliance logic lives in `config/`, `pipeline/`, `readme/`, and
    `stages/`**: Do not embed classification, policy rules, or overlay routing
    directly inside command handlers.

## Testing

```bash
fx bazel test --config=host //tools/check-licenses/cmd:cmd_test
fx bazel test --config=host //tools/check-licenses/cmd:docs_contract_test
```
