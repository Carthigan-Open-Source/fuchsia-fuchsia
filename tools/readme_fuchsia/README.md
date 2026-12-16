# `readme_fuchsia`

`readme_fuchsia` (`//tools/readme_fuchsia`) is Fuchsia's standalone Go library
and host CLI for parsing, validating, querying, editing, and canonically
formatting `README.fuchsia` third-party metadata files. It powers
`fx readme_fuchsia`, SHAC static checks (`//scripts/shac/readme_fuchsia.star`),
and `//tools/check-licenses`.

## Using `readme_fuchsia`

-   **User Guides**:
    -   [Overview & Presubmit Guide (`docs/users/overview.md`)](docs/users/overview.md):
        How `readme_fuchsia` supports security reviews, freshness tracking, and
        license compliance, and how `static_checks` / SHAC presubmit checks
        work.
    -   [CLI Usage (`docs/users/cli.md`)](docs/users/cli.md): Building and
        running `fx readme_fuchsia` (`validate`, `format`, `get`, `set`, `add`),
        multi-block targeting (`--block`), SHAC JSON findings output, and
        policy-exception workflows.
-   **File Format & Templates**:
    -   [README.fuchsia File Syntax](/docs/development/source_code/third-party-metadata.md):
        Public Fuchsia policy and directive reference.
    -   [`README.fuchsia.template`](README.fuchsia.template): Annotated starter
        template for new third-party projects.
-   **Go Library Quickstart**:

    ```go
    import "go.fuchsia.dev/fuchsia/tools/readme_fuchsia"

    readmes, err := readme_fuchsia.ParseFile("path/to/README.fuchsia")
    errs := readme_fuchsia.Validate("path/to/project/root", readmes)
    formatted := readme_fuchsia.Format(readmes)
    ```

## Developing `readme_fuchsia`

-   [Engineering Guide (`AGENTS.md`)](AGENTS.md): Engineering principles, build
    and test commands, and complete documentation index.
-   [Ontology & Conceptual Model](docs/ontology.md): Canonical definitions and
    relationships for `Metadata File`, `Project Block`, `Directive`, `Alias`,
    `Unknown Field`, `Finding`, `Virtual README`, and `Project Root`.
-   [System Architecture & Package Guide](docs/architecture.md): Dependency
    boundaries, file-by-file internals, reflection-driven schema rules (adding
    or removing directives), SHAC/check-licenses integration, and concern
    ownership.
-   [PRD (`docs/designs/0000_prd.md`)](docs/designs/0000_prd.md): Product
    motivation, downstream consumers, goals, and non-goals.
-   [Design Docs](docs/designs/README.md): Conceptual design documents
    explaining non-trivial evolutions (*what* and *why*).
