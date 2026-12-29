# Adding License Patterns, Allowlists & Policy Configs

All compliance rules live as declarative data under `assets/` (in public
`//tools/check-licenses/assets/` or in a companion vendor overlay). Any `.json`
file under an included overlay's `configs/` subtree (excluding `config.json`
and `template.json`) is strictly decoded with the unified `ConfigFile` schema
in [`config/types.go`](../../config/types.go) (unknown JSON fields and trailing
tokens are rejected, and `.json` files outside `configs/` are ignored).

## 1. License Classifier Patterns (`assets/patterns/`)

Patterns are loaded by `github.com/google/licenseclassifier/v2` from
`assets/patterns/<MatchType>/<SPDXID>/<variant>.txt`.

-   **Default-approved categories** (no `allowed_licenses` entry required):
    `Approved`, `Permissive`, `Notice`, `Unencumbered`. Adding a pattern under
    these categories marks matching license texts as approved without going
    through `allowed_licenses/`, so new license classifications here require
    OSRB review first.
-   **Allowlist-gated categories** (require an OSRB-approved entry under
    `allowed_licenses/`): `Exception`, `Reciprocal`, `Restricted`, and vendor
    `Proprietary`.
-   **Internal helper categories** (filtered out before reporting matches):
    `_Choice`, `_Header`, `_Supplement`.
-   **Workflow**:
    1.  Confirm whether the license is public or proprietary (put proprietary
        texts in the owning vendor overlay).
    2.  Place the plain-text snippet under
        `assets/patterns/<MatchType>/<SPDXID>/<descriptive_name>.txt`.
    3.  Test recognition with:

        ```bash
        fx check-licenses classify <path/to/license_file>
        ```

        (`classify` loads both public patterns and any present vendor pattern
        overlay via `MasterConfig.Classify.PatternDirs`.)
    4.  If the category is allowlist-gated and `<SPDXID>` is brand new, wait
        until OSRB review is approved before creating the initial file under
        `assets/configs/allowed_licenses/<Category>/<SPDXID>/` (which also
        registers the category for future `allowlist add` calls).

## 2. License Allowlists (`assets/configs/allowed_licenses/`)

Path convention: `allowed_licenses/<Category>/<SPDXID>/<project>.json`.

Every entry under `allowed_licenses/` records formal legal approval from
Fuchsia's Open Source Review Board (OSRB). Obtain OSRB approval **before**
adding an allowlist entry or uploading a CL via the
[OSRB Process](/docs/contribute/governance/policy/osrb-process.md) and the
[OSRB Issue Tracker template](https://issuetracker.google.com/issues/new?component=1477857&template=1911599).
Do **not** reuse a feature, bringup, or general tracking bug.

-   **Prefer the CLI** after OSRB approval when the license category already
    exists:

    ```bash
    fx check-licenses allowlist add -bug <OSRB_BUG_ID> -desc "<OSRB approval reason>" <SPDXID> <project_path>
    ```

-   **JSON schema**:

    ```json
    {
        "allowed_licenses": {
            "<SPDXID>": [
                {
                    "bug": "<OSRB_BUG_ID>",
                    "description": "<OSRB approval context>",
                    "paths": [
                        "<repo-relative-path>"
                    ]
                }
            ]
        }
    }
    ```

-   **Invariants**:
    -   `"bug"` must reference an approved OSRB issue (Buganizer component
        `1477857`), never a general feature or bringup bug. Use bare numeric
        Buganizer IDs consistently where possible.
    -   Paths are normalized (`//` and leading `/` stripped, cleaned) and match
        against a file's relative path or its enclosing project root.
    -   `allowlist add` rejects `"Uncategorized"` licenses. Do **not** manually
        create `<Category>/<SPDXID>/` to work around this error; obtain OSRB
        approval first, then add the initial entry under
        `<Category>/<SPDXID>/` with the approved OSRB bug ID.

## 3. Policy Exceptions (`assets/configs/policy_exceptions/`)

Path convention: `policy_exceptions/<CheckName>/<project>.json`.

`AllLicenseTextsMustBeRecognized` and `AllProjectsMustHaveALicense` exceptions
waive unrecognized or missing licenses (and `AllLicenseTextsMustBeRecognized`
also satisfies `AllProjectsMustHaveALicense`). Obtain OSRB approval (component
`1477857`, using the
[OSRB Issue Tracker template](https://issuetracker.google.com/issues/new?component=1477857&template=1911599))
**before** adding entries for either check. Non-license policy exceptions
(`AllFuchsiaAuthorSourceFilesMustHaveCopyrightHeaders`,
`AllProjectsMustHaveAReadme`) require a regular tracking bug.

-   **Prefer the CLI**:

    ```bash
    fx check-licenses policy add -bug <BUG_ID> -desc "<reason>" <CHECK_NAME> <target_path>
    ```

-   **Active check names**:
    -   `AllLicenseTextsMustBeRecognized` (file-scoped): License file with zero
        classifier matches.
    -   `AllFuchsiaAuthorSourceFilesMustHaveCopyrightHeaders` (file-scoped):
        First-party source file missing a Fuchsia copyright header.
    -   `AllProjectsMustHaveALicense` (project-scoped): Third-party project
        without any recognized (or `AllLicenseTextsMustBeRecognized`-exempted)
        license file. Also honored by standalone `fx readme_fuchsia validate`.
    -   `AllProjectsMustHaveAReadme` (project-scoped): Third-party project with
        no `README.fuchsia` or fallback manifest.
    -   `AllLicenseTypesMustBeRecognized` (file-scoped): Accepted by
        `policy add`, though not currently emitted by `stages/validate`.
    -   `ReadmeFuchsiaNeedsUpdate`: Legacy burndown key checked by
        `readme/validate.go` to skip strict `readme_fuchsia` validation for
        listed directories. Not in `validPolicyChecks` (rejected by
        `fx check-licenses policy add`).
-   **JSON schema**:

    ```json
    {
        "policy_exceptions": {
            "<CHECK_NAME>": [
                {
                    "bug": "<BUG_ID>",
                    "description": "<reason>",
                    "paths": [
                        "<repo-relative-path>"
                    ]
                }
            ]
        }
    }
    ```

-   **Bug requirements (`IsBugRequired`)**: A real, non-placeholder bug ID is
    required (empty strings, whitespace, `BUG_ID`, `OSRB_BUG_ID`, and `TODO...`
    placeholders are rejected by `ValidateBugID` and `config/builder.go`) unless
    the config sets `"require_bug": false`, sets `"is_baseline": true`, or uses
    one of the baseline basenames (`default.json`, `hidden_dirs.json`,
    `test_dirs.json`, `bazel_vendor.json`).

## 4. Barriers, Skips & Extension Lists

-   **Barriers (`assets/configs/barriers/*.json`)**: Stop parent project
    inheritance; optional `exceptions` push the boundary down inside container
    directories (such as `third_party/rust_crates`).

    ```json
    {
        "barriers": [
            {
                "bug": "<BUG_ID>",
                "description": "<reason>",
                "paths": ["third_party"],
                "exceptions": ["third_party/rust_crates"]
            }
        ]
    }
    ```

-   **Skips (`assets/configs/skips/*.json`)**: Exclude exact repo-relative
    prefixes (`paths`) or matching path components anywhere in the tree
    (`"skipAnywhere": true`) during Stage 1 discovery. Note that `builder.go`
    checks skip bug requirements with its own list (`default.json`,
    `test_dirs.json`, `bazel_vendor.json`).
-   **Target extensions (`assets/configs/target_extensions/*.json`)**: Source
    file extensions whose leading 150 comment lines are classified in Stage 4
    (`{"target_extensions": {"description": "...", "extensions": [".go"]}}`).
-   **Copyright extensions (`assets/configs/copyright_extensions/*.json`)**:
    First-party source file extensions checked for Fuchsia copyright headers in
    Stage 5 (`{"copyright_extensions": {"description": "...", "extensions": [".go"]}}`).
    If adding a new extension, also verify `CommentPrefixes` in
    [`stages/validate/copyright.go`](../../stages/validate/copyright.go) has a
    lowercase mapping for it.

## Verification

After any asset edit, run:

```bash
fx bazel test --config=host //tools/check-licenses/...
fx check-licenses validate
fx lint-terms
```
