# Adding License Patterns, Allowlists & Policy Configs

All compliance rules live as declarative data under `assets/` (in public
`//tools/check-licenses/assets/` or in a companion vendor overlay). Any `.json`
file under an included `assets/` tree (outside `patterns/`, excluding
`config.json` and `template.json`) is parsed with the unified `ConfigFile`
schema in [`config/types.go`](../../config/types.go).

## 1. License Classifier Patterns (`assets/patterns/`)

Patterns are loaded by `github.com/google/licenseclassifier/v2` from
`assets/patterns/<MatchType>/<SPDXID>/<variant>.txt`.

-   **Default-approved categories** (no `allowed_licenses` entry required):
    `Approved`, `Permissive`, `Notice`, `Unencumbered`.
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
    4.  If the category is allowlist-gated and `<SPDXID>` is brand new, also
        create the initial OSRB-approved file under
        `assets/configs/allowed_licenses/<Category>/<SPDXID>/` so
        `allowlist add` knows its category.

## 2. License Allowlists (`assets/configs/allowed_licenses/`)

Path convention: `allowed_licenses/<Category>/<SPDXID>/<project>.json`.

-   **Prefer the CLI** when the license category already exists:

    ```bash
    fx check-licenses allowlist add -bug <BUG_ID> -desc "<reason>" <SPDXID> <project_path>
    ```

-   **JSON schema**:

    ```json
    {
        "allowed_licenses": {
            "<SPDXID>": [
                {
                    "bug": "<BUG_ID>",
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
    -   Use bare numeric Buganizer IDs consistently where possible.
    -   Paths are normalized (`//` and leading `/` stripped, cleaned) and match
        against a file's relative path or its enclosing project root.
    -   `allowlist add` rejects `"Uncategorized"` licenses; obtain OSRB review
        and add the first file under `<Category>/<SPDXID>/` manually.

## 3. Policy Exceptions (`assets/configs/policy_exceptions/`)

Path convention: `policy_exceptions/<CheckName>/<project>.json`.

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

-   **Bug requirements (`IsBugRequired`)**: A bug is required unless the config
    sets `"require_bug": false`, sets `"is_baseline": true`, or uses one of the
    baseline basenames (`default.json`, `hidden_dirs.json`, `test_dirs.json`,
    `bazel_vendor.json`).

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
