# `tools/devshell/fx_cli`

`tools/devshell/fx_cli` is the Python CLI front door, command locator, Bazel
host-tool builder/stager, metrics engine, built-in subcommand package, and
standalone reference-doc generator for `fx`.

## Using `fx`

-   [`fx` Workflows](../../../docs/development/build/fx.md): End-user guide for
    setting up and running `fx` (published to `fuchsia.dev`).
-   [Devshell Reference](../README.md): Authoring, migrating, and testing
    devshell subcommands and metadata headers.

## Developing `fx_cli`

-   [Engineering Guide (`AGENTS.md`)](AGENTS.md): Package and ownership map,
    engineering constraints, verification commands, and the complete
    documentation index.
-   [Ontology & Conceptual Model](docs/ontology.md): Canonical definitions and
    relationships for dispatch tiers, registry entries, host-tool bundles,
    staging, stamps, locks, prebuilt isolation, metrics, and `helpdoc`.
-   [System Architecture](docs/architecture.md): Module dependency DAG,
    end-to-end dispatch/staging/metrics/docsgen runtime flows, and the
    layer-by-layer documentation map.
-   [Design 0001: `fx` CLI Restructuring](docs/designs/0001_fx_cli_restructuring.md):
    Conceptual design rationale (*what* and *why*) behind registry-driven
    host tools, isolated runtimes, and the Python CLI transition.
-   [Built-in Subcommands (`fx_builtins`)](fx_builtins/README.md): Package
    layout, `@builtin` registration, concern boundaries, and unit-test commands
    for the `fx_builtins/` package.
