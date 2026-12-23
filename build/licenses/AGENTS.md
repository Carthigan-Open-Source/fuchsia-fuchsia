# Developing `build/licenses` (`AGENTS.md`)

This guide is for **coding agents developing `//build/licenses/`**. For GN
authoring usage see [`docs/users/overview.md`](docs/users/overview.md).

-   **Issue Tracker Component**: Buganizer `1478402` (recorded in
    [`METADATA.textproto`](METADATA.textproto)).
-   **Ownership**: [`OWNERS`](OWNERS) (also included by
    `//tools/check-licenses/OWNERS` and `//tools/readme_fuchsia/OWNERS`).

## Engineering Principles

1.  **Hermetic build-time collection & strict depfile tracking**:
    -   Route every filesystem read and directory walk inside
        `build/licenses/python/` through `FileAccess` so Ninja depfiles record
        all visited inputs (including `README.fuchsia` and license files
        discovered via fallback scans).
    -   Keep `generated_licenses_spdx` targets fast in default developer builds
        via `generate_licenses_spdx_stubs = true`, while preserving exact golden
        verification with `generate_stub = false`.
2.  **Fail closed at metadata boundaries**:
    -   Validate GN metadata JSON entries strictly in
        `gn_license_metadata.py` (reject unknown dict shapes and conflicting
        duplicate entries for the same `target_label`).
    -   Preserve `GnLabel` invariants (`//`-rooted, no `///`, no `..` escaping
        above `//`).
    -   Report unlicensed third-party targets, missing license files, and
        dangling `applicable_licenses` references as typed `CollectorErrorKind`
        diagnostics rather than silently dropping them.
3.  **Reuse shared SPDX types & respect sibling `README.fuchsia` contracts**:
    -   Reuse `//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/tools/licenses:spdx_types`
        and `//build/python/modules/depfile` rather than writing custom JSON or
        depfile serializers.
    -   Keep `python/readme_fuchsia.py` aligned with `//tools/readme_fuchsia`
        (multi-block `DEPENDENCY DIVIDER`/`Location`, comma-split `License File`
        and `Generated Notice File`, `First Party`, and sorted `vendor/*/`
        overlay precedence before `tools/check-licenses/assets/readmes/`).
    -   Keep Python modules strictly type-checked (`enable_mypy` defaults to
        `true` on `python_binary` and `python_host_test`), and keep the literal
        `sources` list on `generated_licenses_spdx_tool` in `python/BUILD.gn`
        so `//build/shac.star` type-checking coverage sees every file.
4.  **Open-source neutrality**:
    -   `//build/licenses` lives in public `fuchsia.git`. Never commit
        restricted terms, internal URLs, or private paths beyond generic
        overlay lookup logic.
5.  **Documentation & design doc discipline**:
    -   Keep end-user guides (`docs/users/`), conceptual and system docs
        (`docs/ontology.md`, `docs/architecture.md`, `docs/designs/`),
        component guides (`python/README.md`), and coding-agent rules
        (`AGENTS.md`) strictly separate.
    -   Design documents (`docs/designs/NNNN_<slug>.md`) explain **what** and
        **why** only (no code snippets, structs, wire dumps, or CL rollout
        plans).
    -   **Never use Markdown tables** (`|` pipe tables or grid tables) anywhere
        under `//build/licenses/`; use nested or bold lead-in bullet lists and
        plain ASCII punctuation.
    -   Keep the Documentation Index below and `docs_contract_test_data` in
        [`python/BUILD.gn`](python/BUILD.gn) synchronized when adding or
        removing `.md` files.

## Build, Lint & Test

-   **Test group wiring**: `//build/licenses:tests` is included directly in
    `//build:tests` (`//build/BUILD.gn`), aggregating
    `//build/licenses/python:host_tests(${host_toolchain})` and
    `//build/licenses/tests:golden_test`.
-   **Run Python unit tests via `fx test`** (if not already in your build graph,
    run `fx add-test //build/licenses:tests` or pass `--with-test
    //build/licenses:tests` to `fx set`):

    ```bash
    fx test --host //build/licenses/python
    ```

-   **Run the doc contract test directly with Python**:

    ```bash
    ./scripts/fuchsia-vendored-python build/licenses/python/docs_contract_test.py
    ```

-   **Run the GN golden SPDX build test**:

    ```bash
    fx build //build/licenses/tests:golden_test
    ```

-   **Format, lint, and check restricted terms** before committing:

    ```bash
    fx format-code
    fx lint
    fx lint-terms  # when available (checkouts with vendor/google)
    ```

## Documentation Index

Maintain this list of all documentation files under `//build/licenses/` (and
register any new Markdown file in `docs_contract_test_data` in
[`python/BUILD.gn`](python/BUILD.gn)):

-   **Top-Level & Architecture**:
    -   [`README.md`](README.md): Entry point and quickstart router.
    -   [`AGENTS.md`](AGENTS.md): Coding-agent engineering principles, build
        and test workflow, and documentation index.
    -   [`docs/ontology.md`](docs/ontology.md): Authoritative conceptual model
        (`License Target`, `Applicable Licenses`, `Third-Party Resource`,
        `Host Barrier`, `Sentinel License`, `Metadata File`, `SPDX Document`,
        `Stub SPDX`).
    -   [`docs/architecture.md`](docs/architecture.md): `BUILDCONFIG.gn`
        metadata wiring, GN-to-Python pipeline, `python/readme_fuchsia.py` vs.
        `//tools/readme_fuchsia`, GN-to-Bazel bridge, and concern boundaries.
-   **User Guides (`docs/users/`)**:
    -   [`docs/users/overview.md`](docs/users/overview.md): Declaring
        `license()` targets, attaching `applicable_licenses`, generating SPDX
        output, and resolving collection errors.
-   **Design Documents (`docs/designs/`)**:
    -   [`docs/designs/README.md`](docs/designs/README.md): Authoring rules and
        naming convention (`NNNN_<slug>.md`) for design documents.
    -   [`docs/designs/0000_prd.md`](docs/designs/0000_prd.md): Product
        requirements, consumers, goals, and non-goals.
-   **Component Developer Guides**:
    -   [`python/README.md`](python/README.md): Python SPDX collector modules,
        `common_sources` / mypy conventions, CLI flags, and testing.
-   **External Touchpoints & Cross-Links**:
    -   [`//build/config/BUILDCONFIG.gn`](/build/config/BUILDCONFIG.gn):
        Built-in GN target wrappers emitting `applicable_licenses` metadata and
        `applicable_licenses_host_barrier`.
    -   [`//build/bazel/licenses/BUILD.gn`](/build/bazel/licenses/BUILD.gn):
        GN-to-Bazel SPDX aggregation bridge
        (`legacy_ninja_build_outputs_licenses_spdx`).
    -   [`//build/bazel/bazel_action.gni`](/build/bazel/bazel_action.gni) &
        [`//build/bazel/bazel_inputs.gni`](/build/bazel/bazel_inputs.gni):
        Per-action and per-input SPDX generation wrappers.
    -   [`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl`](/build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl):
        Bazel SDK licensing rules (`fuchsia_licenses_collection`,
        `fuchsia_licenses_spdx`, `fuchsia_licenses_classification`,
        `fuchsia_licenses_notice`, `fuchsia_licenses_review`).
    -   [`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/tools/licenses/BUILD.gn`](/build/bazel_sdk/bazel_rules_fuchsia/fuchsia/tools/licenses/BUILD.gn):
        Shared `spdx_types` Python library consumed by `spdx_writer.py`.
    -   [`//tools/check-licenses/README.md`](/tools/check-licenses/README.md):
        Repository-wide Go license compliance scanner and CLI.
    -   [`//tools/readme_fuchsia/README.md`](/tools/readme_fuchsia/README.md):
        Standalone `README.fuchsia` Go parser, validator, and formatter.
