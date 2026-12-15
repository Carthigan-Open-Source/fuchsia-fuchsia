# `check-licenses` User Overview & Presubmit Guide

`check-licenses` verifies that Fuchsia's source tree follows Fuchsia's
open-source licensing policy: third-party projects have valid `README.fuchsia`
metadata and recognized, approved licenses, and first-party source files carry
the required Fuchsia copyright header.

-   **CLI Reference**: See [CLI Reference (`docs/users/cli.md`)](cli.md) for
    all `fx check-licenses` subcommands, flags, and exit codes.
-   **Single-File `README.fuchsia` Guide**: See
    [`//tools/readme_fuchsia/docs/users/overview.md`](/tools/readme_fuchsia/docs/users/overview.md)
    for editing/validating individual `README.fuchsia` files and
    `third_party_readme_update` presubmit rules.
-   **Build-Time SPDX Collection**: See
    [`//build/licenses/docs/users/overview.md`](/build/licenses/docs/users/overview.md)
    for GN `license()` / `generated_licenses_spdx()` targets and
    [`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl`](/build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl)
    for Bazel SDK rules.
-   **Policy Questions**: Consult
    [Open Source Licensing Policies](/docs/contribute/governance/policy/open-source-licensing-policies.md)
    and [OSRB Process](/docs/contribute/governance/policy/osrb-process.md). Do
    not contact tool owners for legal advice.

## Which Tool Should I Use?

-   **`fx readme_fuchsia`**: Fast single-file parsing, formatting, querying,
    editing (`get`, `set`, `add`), and schema validation of `README.fuchsia`.
-   **`fx check-licenses`**: Repository-wide and project-level compliance:
    license text classification, `NOTICE.fuchsia` consolidation, copyright
    header checks, policy exceptions, license allowlists, and GN-scoped notice /
    SPDX generation.
-   **`//build/licenses` (GN) & `bazel_rules_fuchsia` (Bazel)**: Build-time
    target-graph SPDX generation for shipped products, packages, and SDK inputs.

## How Presubmit (`check_licenses` SHAC Check) Works

`//bundles/buildbot/static_checks` builds `//tools/check-licenses`, and
`//scripts/shac/check_licenses.star` selects one of two modes automatically:

-   **Incremental mode (default for routine CLs)**: Runs
    `check-licenses project check --fast --format=json` with a file list of
    non-deleted affected files and emits inline Gerrit findings.
-   **Full mode (`validate`)**: Triggers when no affected-file list is
    provided, more than 100 files changed, any changed file touches
    `manifests/`, `jiri.lock`, or `tools/check-licenses/assets/`, or any
    deleted file touches `third_party/`, `vendor/`, `*README.fuchsia`, or
    `*LICENSE*`.
-   **Local git hooks**: `check_licenses` is skipped by default in local human
    git hooks due to runtime latency; run it explicitly before uploading when
    touching licenses, third-party code, or new source files.

## Common Remediation Workflows

-   **Run the presubmit check locally**:

    ```bash
    fx lint --only check_licenses
    ```

-   **Check changed files or a single project**:

    ```bash
    fx check-licenses project check //third_party/zlib/README.fuchsia
    fx check-licenses project check -fast //third_party/zlib/LICENSE
    ```

-   **Inspect which project owns a path**:

    ```bash
    fx check-licenses project info //third_party/zlib/zlib.h
    ```

-   **Refresh `README.fuchsia` and `NOTICE.fuchsia` after a third-party roll**:

    ```bash
    fx check-licenses project update -stdout //third_party/zlib
    fx check-licenses project update //third_party/zlib
    ```

-   **Add a missing Fuchsia copyright header to a first-party file**:

    ```bash
    fx check-licenses copyright check //tools/foo/bar.go
    fx check-licenses copyright add //tools/foo/bar.go
    ```

-   **Record an OSRB-approved license allowlist entry** (obtain OSRB approval
    first via the
    [OSRB Process](/docs/contribute/governance/policy/osrb-process.md) and the
    [OSRB Issue Tracker template](https://issuetracker.google.com/issues/new?component=1477857&template=1911599);
    do **not** add an allowlist entry before OSRB approves, and do **not** pass
    a general feature or bringup bug ID; flags must come before positional
    arguments):

    ```bash
    fx check-licenses allowlist add -bug <OSRB_BUG_ID> -desc "<OSRB approval reason>" <SPDX_ID> <project_path>
    ```

-   **Record a bug-tracked policy exception** (valid check names:
    `AllLicenseTextsMustBeRecognized`, `AllLicenseTypesMustBeRecognized`,
    `AllFuchsiaAuthorSourceFilesMustHaveCopyrightHeaders`,
    `AllProjectsMustHaveALicense`, `AllProjectsMustHaveAReadme`; obtain OSRB
    approval in component `1477857` first for `AllLicenseTextsMustBeRecognized`
    and `AllProjectsMustHaveALicense`):

    ```bash
    fx check-licenses policy add -bug <BUG_ID> -desc "<reason>" <CHECK_NAME> <target_path>
    ```

-   **Auto-remediate across a subtree** (note: `fix` writes placeholder `TODO`
    bug strings for new exceptions and allowlists, which fail `validate` and
    SHAC until replaced; prefer targeted commands like `copyright add` or
    `project update` when license or policy errors exist, and obtain approved
    OSRB bugs from component `1477857` for allowlists and
    `AllLicenseTextsMustBeRecognized` / `AllProjectsMustHaveALicense`
    exceptions before uploading or submitting):

    ```bash
    fx check-licenses fix //third_party/foo
    ```
