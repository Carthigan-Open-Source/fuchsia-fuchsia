# Developing `check-licenses` (`AGENTS.md`)

This guide is for **coding agents developing `//tools/check-licenses/`**. For
end-user CLI usage see [`docs/users/cli.md`](docs/users/cli.md), and for adding
patterns, policies, or vendor overlays see
[`docs/extending/index.md`](docs/extending/index.md).

-   **Issue Tracker Component**: Buganizer `1478402` (recorded in
    [`METADATA.textproto`](METADATA.textproto)).
-   **Ownership**: [`OWNERS`](OWNERS) (`include /build/licenses/OWNERS`).

## Engineering Principles

1.  **Clear pipeline stages & strict dependency direction**:
    -   Keep the six-stage pipeline (`discover` -> `boundary` -> `prune` ->
        `classify` -> `validate` -> `report`) decoupled behind the narrow
        interfaces in [`pipeline/interfaces.go`](pipeline/interfaces.go).
    -   Dependencies flow inward toward `pipeline`, `config`, `readme`,
        `metrics`, and `//tools/readme_fuchsia:readme_fuchsia_lib`. Never
        import `cmd/` from library or stage packages, and never create cycles
        between stages.
    -   Keep `metrics` zero-dependency (Go stdlib only) and pass configuration
        explicitly instead of adding global mutable state.
2.  **Strict boundary validation & explicit config rules**:
    -   Validate untrusted inputs once at external boundaries (CLI flags, path
        confinement in `cmd/common.go`, JSON config assembly in
        `config/builder.go`, and `README.fuchsia` parsing via
        `//tools/readme_fuchsia`).
    -   Every `allowlist add` and `policy add` entry requires an explicit
        tracking bug and description unless covered by a baseline exception in
        `config/types.go`.
    -   Never silently swallow path traversal outside `FUCHSIA_DIR`; reject
        escaped paths via `ResolveAndValidatePath`.
3.  **Reuse before building & prune dead legacy code**:
    -   Delegate `README.fuchsia` parsing, canonical formatting, and single-file
        schema validation to `//tools/readme_fuchsia:readme_fuchsia_lib` rather
        than duplicating directive rules inside `check-licenses`.
    -   Prefer the Go standard library and existing in-tree dependencies over
        introducing new third-party modules.
    -   Avoid extending legacy v1 remnants (unused `generate` flags or legacy
        unused metric vars); remove them when changing adjacent code.
4.  **Open-source & overlay neutrality**:
    -   `//tools/check-licenses` lives in public `fuchsia.git`. Never commit
        restricted terms, unannounced product names, internal-only URLs, or
        private project paths into public source files, configs, tests, docs,
        or commit messages.
    -   Private patterns, allowlists, policy exceptions, and virtual
        `README.fuchsia` files belong in their owning vendor repository's
        `tools/check-licenses/assets/` overlay (routed by `AssetRootFor` in
        `config/types.go`). Missing optional overlays must never break
        open-source config assembly.
5.  **Documentation & design doc discipline**:
    -   Keep end-user guides (`docs/users/`), extension guides
        (`docs/extending/`), conceptual and system docs (`docs/ontology.md`,
        `docs/architecture.md`, `docs/designs/`), component developer guides
        (`<pkg>/README.md`), and coding-agent rules (`AGENTS.md`) strictly
        separate.
    -   Design documents (`docs/designs/NNNN_<slug>.md`) explain **what** the
        tool does and **why** (context, goals, non-goals, conceptual model,
        invariants, trade-offs). Omit code snippets, struct definitions, wire
        dumps, and multi-CL rollout plans.
    -   Keep `README.md`, `docs/architecture.md`, `docs/users/cli.md`, affected
        component `README.md`s, and the Documentation Index below synchronized
        whenever subcommands, flags, configs, pipeline stages, or file layouts
        change.
    -   **Never use Markdown tables** (`|` pipe tables or grid tables) anywhere
        under `//tools/check-licenses/`; use nested or bold lead-in bullet lists
        so diffs remain clean and reviewable. Use plain ASCII punctuation
        (avoid Unicode dashes such as em-dash) to satisfy SHAC's
        `confusing_characters` check.

## Build, Lint & Test

-   **Build source of truth**: [`BUILD.bazel`](BUILD.bazel) (plus package-local
    `BUILD.bazel` files in `cmd/`, `metrics/`, `testutil/`, and `util/`) defines
    all Go libraries, host binaries, and host tests. [`BUILD.gn`](BUILD.gn) is a
    thin `bazel_host_tool` bridge exposing `check-licenses` to GN and `fx`.
-   **Run all unit and doc contract tests** (discovered automatically by
    `//tools:bazel_tests` via `//tools/...`; do not add rollup `test_suite()`
    targets):

    ```bash
    fx bazel test --config=host //tools/check-licenses/...
    ```

    When `//tools:tests` (or `//tools:tests_no_e2e`) is in your `fx set` graph
    (matching infra's runner), you can also run via `fx test --host`.
-   **Run only the documentation contract test**:

    ```bash
    fx bazel test --config=host //tools/check-licenses/cmd:docs_contract_test
    ```

-   **Build the standalone host binary**:

    ```bash
    fx build --host //tools/check-licenses
    ```

-   **Run against the checkout** (via `//tools/devshell/contrib/check-licenses`):

    ```bash
    fx check-licenses validate
    ```

-   **Verify sibling library tests** when changing `readme_fuchsia` integration
    contracts:

    ```bash
    fx bazel test --config=host //tools/readme_fuchsia/...
    ```

-   **Format, lint, and check restricted terms** before committing:

    ```bash
    fx format-code
    fx lint
    fx lint-terms
    ```

## Documentation Index

Maintain this list of all documentation files under `//tools/check-licenses/`
(and register any new Markdown file in `docs_contract_test_data` in
[`BUILD.bazel`](BUILD.bazel) so `//tools/check-licenses/cmd:docs_contract_test`
validates it):

-   **Top-Level & Architecture**:
    -   [`README.md`](README.md): Tool entry point and quickstart router.
    -   [`AGENTS.md`](AGENTS.md): Coding-agent engineering principles, build
        and test workflow, and complete documentation index.
    -   [`docs/ontology.md`](docs/ontology.md): Authoritative conceptual model
        (`Project`, `Barrier`, `Skip Rule`, `Metadata Source`,
        `Virtual README`, `License Pattern`, `License Match`,
        `License Allowlist`, `Policy Exception`, `Compliance Error`,
        `Asset Overlay`).
    -   [`docs/architecture.md`](docs/architecture.md): Six-stage pipeline DAG,
        package inventory, config overlay assembly, SHAC integration, concern
        and concern ownership.
-   **User Guides (`docs/users/`)**:
    -   [`docs/users/overview.md`](docs/users/overview.md): Contributor
        overview covering policy purpose, SHAC `check_licenses` presubmit
        behavior, and common local remediation workflows.
    -   [`docs/users/cli.md`](docs/users/cli.md): Complete `fx check-licenses`
        subcommand reference, flags, exit codes, path resolution, and quirks.
-   **Extending Guides (`docs/extending/`)**:
    -   [`docs/extending/index.md`](docs/extending/index.md): Landing page for
        extension points and ownership boundaries.
    -   [`docs/extending/overlays.md`](docs/extending/overlays.md): Adding and
        structuring companion or vendor `assets/` overlays.
    -   [`docs/extending/patterns_and_policies.md`](docs/extending/patterns_and_policies.md):
        Adding classifier patterns, allowlists, policy exceptions, barriers,
        skips, and extension lists.
    -   [`docs/extending/ecosystems_and_stages.md`](docs/extending/ecosystems_and_stages.md):
        Adding ecosystem metadata generators, pipeline stages, and report
        renderers.
-   **Design Documents (`docs/designs/`)**:
    -   [`docs/designs/README.md`](docs/designs/README.md): Authoring rules and
        naming convention (`NNNN_<slug>.md`) for design documents.
    -   [`docs/designs/0000_prd.md`](docs/designs/0000_prd.md): Product
        requirements, consumers, goals, and non-goals.
-   **Component Developer Guides**:
    -   [`cmd/README.md`](cmd/README.md): CLI binary package, subcommand
        registration, default `validate` fallback, path confinement, and
        `docs_contract_test.go`.
    -   [`config/README.md`](config/README.md): `MasterConfig`, `ConfigFile`
        schemas, Jiri manifest inspection, overlay discovery, and mutators.
    -   [`pipeline/README.md`](pipeline/README.md): Stage interfaces, core data
        types, concurrency topology, and `Orchestrator`.
    -   [`readme/README.md`](readme/README.md): `readme_fuchsia` adapter,
        project boundary lookup, `NOTICE.fuchsia` synthesis, and ecosystem
        generators (`rust.go`, `dart.go`, `golib.go`).
    -   [`stages/README.md`](stages/README.md): Developer guide covering all six
        pipeline stages (`discover`, `boundary`, `prune`, `classify`,
        `validate`, `report`).
    -   [`metrics/README.md`](metrics/README.md): Zero-dependency dimensional
        counters, timers, registry export, and known metric caveats.
    -   [`util/README.md`](util/README.md): GN `project.json` graph helpers,
        Git helper, and standalone GN helper binaries under `util/cmd/gn/`.
    -   [`build/README.md`](build/README.md): `project_json.gni` GN template
        and relationship to `//build/licenses`.
-   **External Touchpoints & Cross-Links**:
    -   [`//tools/readme_fuchsia/README.md`](/tools/readme_fuchsia/README.md):
        Standalone `README.fuchsia` parser, validator, formatter, and CLI.
    -   [`//build/licenses/README.md`](/build/licenses/README.md): GN
        build-time license metadata and SPDX collection (`license.gni`,
        `generated_licenses_spdx.gni`, Python collector).
    -   [`//build/bazel/licenses/BUILD.gn`](/build/bazel/licenses/BUILD.gn):
        GN-to-Bazel SPDX bridge (`legacy_ninja_build_outputs_licenses_spdx`).
    -   [`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl`](/build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl):
        Bazel SDK licensing rules (`fuchsia_licenses_collection`,
        `fuchsia_licenses_spdx`, `fuchsia_licenses_classification`,
        `fuchsia_licenses_notice`, `fuchsia_licenses_review`).
    -   [`//tools/devshell/contrib/check-licenses`](/tools/devshell/contrib/check-licenses):
        `fx check-licenses` wrapper running Bazel host target.
    -   [`//scripts/shac/check_licenses.star`](/scripts/shac/check_licenses.star):
        SHAC presubmit check (`check_licenses`, registered in
        `//scripts/shac/main.star`).
    -   [`//bundles/buildbot/static_checks/BUILD.gn`](/bundles/buildbot/static_checks/BUILD.gn):
        Buildbot static-checks bundle including `//tools/check-licenses`.
    -   [`//sdk/BUILD.gn`](/sdk/BUILD.gn): Packages pre-generated
        `assets/sdk/NOTICE.fuchsia` via `sdk_notice`.
    -   [`//docs/contribute/governance/policy/open-source-licensing-policies.md`](/docs/contribute/governance/policy/open-source-licensing-policies.md):
        Public Fuchsia open-source licensing policy.
    -   [`//docs/contribute/governance/policy/osrb-process.md`](/docs/contribute/governance/policy/osrb-process.md):
        Third-party OSRB onboarding process.
