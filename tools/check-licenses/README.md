# `check-licenses`

`check-licenses` (`//tools/check-licenses`) is Fuchsia's host Go tool for
repository-wide open-source license compliance. It discovers files, groups them
into projects, classifies license texts against policy patterns, validates
compliance rules (including first-party copyright headers), updates
`README.fuchsia` / `NOTICE.fuchsia` files, and emits notice, SPDX, and SHAC
presubmit findings.

For single-file `README.fuchsia` parsing, schema validation, and formatting, see
[`//tools/readme_fuchsia`](/tools/readme_fuchsia/README.md). For build-time GN
SPDX collection, see [`//build/licenses`](/build/licenses/README.md). For Bazel
SDK licensing rules, see
[`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl`](/build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl).

## Using `check-licenses`

-   **User Guides**:
    -   [Overview & Presubmit Guide (`docs/users/overview.md`)](docs/users/overview.md):
        How `check-licenses` works in SHAC presubmit (full `validate` vs.
        incremental `project check`), how it complements `readme_fuchsia` and
        build-time SPDX generation, and common remediation steps.
    -   [CLI Reference (`docs/users/cli.md`)](docs/users/cli.md): Complete
        reference for `fx check-licenses` subcommands (`validate`, `generate`,
        `fix`, `classify`, `project`, `readme`, `copyright`, `policy`,
        `allowlist`), flags, path resolution, and exit codes.
-   **Policy References**:
    -   [Fuchsia Open Source Licensing Policies](/docs/contribute/governance/policy/open-source-licensing-policies.md):
        Policy rules and compliance contacts. Please do not contact tool owners
        for legal advice.
    -   [Adding Third-Party Code (OSRB)](/docs/contribute/governance/policy/osrb-process.md):
        Review process for introducing new third-party dependencies.
    -   [Third-Party Metadata (`README.fuchsia`)](/docs/development/source_code/third-party-metadata.md):
        Directive syntax and required metadata fields.
-   **Quickstart**:

    ```bash
    fx build --host //tools/check-licenses
    fx check-licenses validate
    fx check-licenses project check //third_party/zlib/README.fuchsia
    ```

## Extending `check-licenses`

-   [Extension Points Index (`docs/extending/index.md`)](docs/extending/index.md):
    Overview of how to extend configurations, patterns, vendor overlays,
    ecosystem generators, and pipeline stages.
-   [Vendor & Repository Overlays (`docs/extending/overlays.md`)](docs/extending/overlays.md):
    Structuring private or companion `assets/` overlays and routing rules.
-   [Patterns, Allowlists & Policy Configs (`docs/extending/patterns_and_policies.md`)](docs/extending/patterns_and_policies.md):
    Adding classifier patterns, allowlists, policy exceptions, barriers, and
    skip rules.
-   [Ecosystem Generators & Pipeline Stages (`docs/extending/ecosystems_and_stages.md`)](docs/extending/ecosystems_and_stages.md):
    Adding synthetic `README.fuchsia` generators, pipeline stages, and report
    renderers.

## Developing `check-licenses`

-   [Engineering Guide (`AGENTS.md`)](AGENTS.md): Engineering principles, build
    and test commands, and complete documentation index.
-   [Ontology & Conceptual Model (`docs/ontology.md`)](docs/ontology.md):
    Canonical definitions for `Project`, `Barrier`, `Skip Rule`,
    `Metadata Source`, `Virtual README`, `License Pattern`, `License Match`,
    `License Allowlist`, `Policy Exception`, `Compliance Error`, and
    `Asset Overlay`.
-   [System Architecture (`docs/architecture.md`)](docs/architecture.md):
    Six-stage pipeline DAG, package inventory, config overlay assembly, SHAC
    integration, and concern boundaries.
-   [PRD (`docs/designs/0000_prd.md`)](docs/designs/0000_prd.md): Product
    motivation, consumers, goals, and non-goals.
-   [Design Docs (`docs/designs/README.md`)](docs/designs/README.md): Conceptual
    design documents explaining non-trivial evolutions (*what* and *why*).
