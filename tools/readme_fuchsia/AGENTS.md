# Developing `readme_fuchsia` (`AGENTS.md`)

This guide is for **coding agents developing `//tools/readme_fuchsia/`**. For
end-user CLI usage see [`docs/users/cli.md`](docs/users/cli.md), and for the
public `README.fuchsia` syntax reference see
[`//docs/development/source_code/third-party-metadata.md`](/docs/development/source_code/third-party-metadata.md).

-   **Issue Tracker Component**: Buganizer `1478402` (recorded in
    [`METADATA.textproto`](METADATA.textproto)).
-   **Ownership**: [`OWNERS`](OWNERS) (`include /build/licenses/OWNERS`).

## Engineering Principles

1.  **Clear conceptual layers & strict dependency direction**:
    -   Keep the core Go library (`go.fuchsia.dev/fuchsia/tools/readme_fuchsia`)
        focused, cohesive, and free of non-stdlib third-party dependencies.
    -   Dependencies flow strictly inward toward `//tools/readme_fuchsia`:
        `//tools/check-licenses`, `//scripts/shac/readme_fuchsia.star`, and
        `//tools/devshell/contrib/readme_fuchsia` consume `readme_fuchsia`,
        never the reverse.
    -   Keep pure data transformations (`Parse`, `Format`, field accessors)
        cleanly separated from filesystem, environment, and process I/O.
    -   Avoid global mutable state outside immutable `init()` schema metadata.
2.  **Strict boundary validation & structured findings**:
    -   Validate untrusted inputs once at external boundaries (CLI arguments,
        file parsing, and schema validation) rather than scattering silent
        fallbacks inside internal helpers.
    -   Report validation failures as structured `Finding` values with accurate
        1-indexed `LineSpan`s, actionable remediation guidance, and optional
        machine-applicable replacements for SHAC.
    -   Preserve unrecognized directives in `UnknownFields` during parsing and
        formatting so data is never silently dropped, while rejecting them in
        strict validation.
3.  **Schema single source of truth & no dead shims**:
    -   Struct field order and `readme` / `multiline` / `separator` struct tags
        on `Readme` in [`types.go`](types.go) are the single source of truth
        governing parsing, field mutation, and canonical formatting.
    -   Prefer the Go standard library over introducing new dependencies.
    -   Delete obsolete compatibility shims and dead code paths once callers
        migrate.
4.  **Open-source & consumer neutrality**:
    -   `//tools/readme_fuchsia` lives in public `fuchsia.git`. Never include
        non-public or restricted terms, internal URLs, or private vendor
        subpaths in source files, tests, docs, or commit messages.
    -   Private allowlist overlays belong outside public `fuchsia.git`, while
        public exclusions live in [`assets/allowlist.json`](assets/allowlist.json).
5.  **Documentation & design doc discipline**:
    -   Keep end-user guides (`docs/users/`), conceptual and system docs
        (`docs/ontology.md`, `docs/architecture.md`, `docs/designs/`), and
        coding-agent instructions (`AGENTS.md`) strictly separate.
    -   Design documents (`docs/designs/NNNN_<slug>.md`) explain **what** the
        tool does and **why** (context, goals, non-goals, conceptual model,
        invariants, trade-offs). Omit code snippets, struct definitions, and
        multi-CL plans.
    -   Keep [`README.md`](README.md), [`docs/architecture.md`](docs/architecture.md),
        [`docs/users/cli.md`](docs/users/cli.md),
        [`README.fuchsia.template`](README.fuchsia.template), the Documentation
        Index below, and
        [`//tools/devshell/contrib/readme_fuchsia`](/tools/devshell/contrib/readme_fuchsia)
        synchronized whenever directives, CLI commands, flags, or file layouts
        change.
    -   **Never use Markdown tables** (`|` pipe tables or grid tables) anywhere
        under `//tools/readme_fuchsia/`; use nested or bold lead-in bullet lists
        so diffs remain clean and reviewable. Use plain ASCII punctuation
        (avoid Unicode dashes such as em-dash) to satisfy SHAC's
        `confusing_characters` check.

## Build, Lint & Test

-   **Build source of truth**: [`BUILD.bazel`](BUILD.bazel) defines all Go
    libraries, the host binary, and host tests. [`BUILD.gn`](BUILD.gn) is a
    thin `bazel_host_tool` bridge exposing the host binary to GN and `fx`.
-   **Run unit tests** (discovered automatically by `//tools:bazel_tests` via
    `//tools/...`; do not add rollup `test_suite()` targets):

    ```bash
    fx bazel test --config=host //tools/readme_fuchsia/...
    ```

    When `//tools:tests` (or `//tools:tests_no_e2e`) is in your `fx set` graph
    (matching infra's runner), you can also run via `fx test --host
    //tools/readme_fuchsia/...`.

-   **Build the standalone host binary**:

    ```bash
    fx build --host //tools/readme_fuchsia:readme_fuchsia
    ```

-   **Verify downstream consumers** whenever changing exported Go types,
    `Finding` JSON fields, `Parse`, `Validate`, `Format`, or CLI flags/exit
    codes (note that `//bundles/buildbot/static_checks` builds this binary for
    SHAC and `//build/licenses/python/readme_fuchsia.py` independently parses
    `Name` and repeated `License File` lines):

    ```bash
    fx bazel test --config=host //tools/check-licenses/...
    ```

-   **Format and lint** before committing:

    ```bash
    fx format-code
    fx lint
    ```

## Documentation Index

Maintain this list of all documentation files under `//tools/readme_fuchsia/`
(and register any new Markdown file in `docs_contract_test_data` in
[`BUILD.bazel`](BUILD.bazel) so `:docs_contract_test` validates it):

-   **Top-Level & Architecture**:
    -   [`README.md`](README.md): Tool entry point and quickstart router.
    -   [`AGENTS.md`](AGENTS.md): Coding-agent engineering principles, build
        and test workflow, and documentation index.
    -   [`docs/ontology.md`](docs/ontology.md): Authoritative conceptual model
        (`Metadata File`, `Project Block`, `Directive`, `Alias`,
        `Unknown Field`, `Finding`, `Virtual README`, `Project Root`).
    -   [`docs/architecture.md`](docs/architecture.md): Dependency boundaries,
        package internals, reflection-driven schema rules, SHAC and
        `check-licenses` integration, and concern ownership.
-   **Component Developer Guides**:
    -   [`cmd/README.md`](cmd/README.md): CLI binary package (`execute`,
        `options`, `commandSpecs`, exit codes, and SHAC JSON findings wire
        contract).
-   **User Guides (`docs/users/`)**:
    -   [`docs/users/overview.md`](docs/users/overview.md): Contributor
        overview covering security/freshness/licensing purpose, `static_checks`
        and SHAC integration (`readme_fuchsia_required_fields` and
        `third_party_readme_update`), and local presubmit remediation.
    -   [`docs/users/cli.md`](docs/users/cli.md): `fx readme_fuchsia`
        subcommands (`validate`, `format`, `get`, `set`, `add`), flags,
        multi-block targeting, and policy exception workflows.
-   **Design Documents (`docs/designs/`)**:
    -   [`docs/designs/README.md`](docs/designs/README.md): Authoring rules and
        naming convention (`NNNN_<slug>.md`) for design documents.
    -   [`docs/designs/0000_prd.md`](docs/designs/0000_prd.md): Product
        requirements, downstream consumers (vulnerability scanning, security
        reviews, freshness tracking, license compliance), goals, and non-goals.
-   **Templates, Assets & External Touchpoints**:
    -   [`README.fuchsia.template`](README.fuchsia.template): Annotated
        canonical `README.fuchsia` template.
    -   [`assets/allowlist.json`](assets/allowlist.json): Public SHAC
        allowlist of excluded prefixes and files.
    -   [`//docs/development/source_code/third-party-metadata.md`](/docs/development/source_code/third-party-metadata.md):
        Public Fuchsia documentation for `README.fuchsia` syntax and policy.
    -   [`//tools/devshell/contrib/readme_fuchsia`](/tools/devshell/contrib/readme_fuchsia):
        `fx readme_fuchsia` wrapper script.
    -   [`//bundles/buildbot/static_checks/BUILD.gn`](/bundles/buildbot/static_checks/BUILD.gn):
        Buildbot static-checks bundle wiring `//tools/readme_fuchsia` into
        presubmit.
    -   [`//scripts/shac/main.star`](/scripts/shac/main.star): SHAC check
        registration entry point.
    -   [`//scripts/shac/readme_fuchsia.star`](/scripts/shac/readme_fuchsia.star):
        SHAC `readme_fuchsia_required_fields` check invoking
        `readme_fuchsia validate`.
    -   [`//scripts/shac/third_party_readme.star`](/scripts/shac/third_party_readme.star):
        Companion SHAC `third_party_readme_update` check enforcing
        `README.fuchsia` updates on `third_party/**` changes.
    -   [`//tools/check-licenses/readme/`](/tools/check-licenses/readme/):
        `check-licenses` adapter wrapping `readme_fuchsia`.
    -   [`//build/licenses/python/readme_fuchsia.py`](/build/licenses/python/readme_fuchsia.py):
        Independent Python `README.fuchsia` parser used during GN SPDX
        generation.
