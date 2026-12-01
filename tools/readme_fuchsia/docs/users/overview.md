# `readme_fuchsia` User Overview & Presubmit Guide

`readme_fuchsia` keeps Fuchsia's `README.fuchsia` third-party metadata files
complete, accurate, and consistently formatted. This guide explains why
contributors encounter `readme_fuchsia` during code review and how it fits into
Fuchsia's presubmit static checks.

-   **Command Reference**: See [CLI Usage (`docs/users/cli.md`)](cli.md) for
    `fx readme_fuchsia` subcommands, flags, and examples.
-   **Directive & Policy Reference**: See
    [`//docs/development/source_code/third-party-metadata.md`](/docs/development/source_code/third-party-metadata.md)
    for required fields and licensing/security definitions.

## Why `README.fuchsia` Accuracy Matters

Every third-party package in Fuchsia relies on its `README.fuchsia` for three
automated pipelines:

-   **Security reviews & vulnerability scanning**: `URL` + `Revision` (or
    `CPEPrefix` + `Version`) identify the exact upstream package for CVE
    tracking, and `Security Critical: yes|no` informs security triage.
-   **Third-party freshness tracking**: The freshness dashboard reads
    `Revision` (and optional `Version` for release-based comparison) to track
    whether dependencies are kept up to date.
-   **License compliance & SPDX attribution**: `License`, `License File`, and
    `Generated Notice File` drive `//tools/check-licenses` compliance checks
    and notice collection, while GN build-time SPDX generation
    (`//build/licenses/python/readme_fuchsia.py`) reads `Name`, `License File`,
    and legacy `License File URL`.

## How Presubmit Static Checks Work

`//tools/readme_fuchsia` is built as part of Fuchsia's static-checks bundle
(`//bundles/buildbot/static_checks`) and participates in two companion SHAC
presubmit checks registered in `//scripts/shac/main.star`:

-   **`readme_fuchsia_required_fields` (`//scripts/shac/readme_fuchsia.star`)**:
    -   Triggers whenever a CL creates or edits a `README.fuchsia` file not
        excluded by [`assets/allowlist.json`](../../assets/allowlist.json).
    -   Runs `readme_fuchsia validate` and reports inline Gerrit findings (with
        suggested replacements for common mistakes such as `true`/`false`
        instead of `yes`/`no`).
-   **`third_party_readme_update` (`//scripts/shac/third_party_readme.star`)**:
    -   Triggers whenever a CL modifies tracked files under `third_party/**`
        (excluding `third_party/rust_crates/**`) that sit beneath an enclosing
        `README.fuchsia`.
    -   Requires the CL to also update that `README.fuchsia` (for example,
        bumping `Revision` and `Version` during an upstream roll) so the
        freshness dashboard stays current.
    -   If a change does not alter the upstream version (for example, a build
        file fix or local formatting change), waive this check by adding a
        commit-message footer with an explanation:

        ```text
        Skip-Readme-Check: Build configuration update only
        ```

## Fixing Presubmit Findings Locally

Run the same checks locally before uploading to Gerrit:

```bash
fx build --host //tools/readme_fuchsia:readme_fuchsia
fx readme_fuchsia format <path/to/README.fuchsia>
fx readme_fuchsia validate <path/to/README.fuchsia>
fx lint --only readme_fuchsia_required_fields,third_party_readme_update
```

Omit explicit file arguments (`--files` or positional paths) when running
`third_party_readme_update` so SHAC retains SCM modification metadata
(`meta.action`). To pre-build all static-check binaries manually, run
`fx build --host //bundles/buildbot/static_checks` (`fx lint` also builds
missing static-check binaries automatically).

If a third-party project legitimately has no license file, omit `License` and
`License File` and register an explicit `AllProjectsMustHaveALicense` policy
exception instead of adding placeholder values:

```bash
fx check-licenses policy add -bug <BUG_ID> AllProjectsMustHaveALicense <project_path>
```
