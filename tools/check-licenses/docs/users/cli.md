# `fx check-licenses` CLI Reference

`fx check-licenses` invokes the host Go binary defined by
`//tools/check-licenses` (via `//tools/devshell/contrib/check-licenses`, which
runs Bazel with `--config=host` and forwards `FUCHSIA_DIR`, `FUCHSIA_BUILD_DIR`,
and `BUILD_WORKING_DIRECTORY`).

## Building & Invoking

```bash
fx build --host //tools/check-licenses
fx check-licenses help
```

-   **Default subcommand fallback**: If the first non-flag argument is missing
    or not a recognized subcommand (`generate`, `validate`, `fix`, `readme`,
    `project`, `policy`, `allowlist`, `copyright`, `classify`, `help`),
    `check-licenses` prepends `validate` automatically.
-   **Path resolution**: Path arguments accept `//`-prefixed repo-relative
    paths (resolved against `FUCHSIA_DIR`), absolute paths inside
    `FUCHSIA_DIR`, or relative paths (resolved against `BUILD_WORKING_DIRECTORY`
    or the current working directory, falling back to `FUCHSIA_DIR` if cwd is
    outside the checkout). Paths escaping `FUCHSIA_DIR` are rejected.
-   **Flag placement for nested subcommands**: Flags must precede positional
    arguments. Except for `project check` (which also accepts `-fuchsia_dir`
    directly), `-fuchsia_dir` belongs on the parent command *before* the nested
    subcommand name (for example, `fx check-licenses readme -fuchsia_dir <dir>
    format <file>`).
-   **Exit codes**:
    -   `0`: Success (`ExitSuccess`).
    -   `1`: Compliance failure or runtime error (`ExitFailure`).
    -   `2`: Flag or argument usage error (`ExitUsageError`).
    -   `3`: System, I/O, or path-resolution error in `copyright check`.

## Top-Level Subcommands

### `help`

Print top-level or subcommand usage text:

```bash
fx check-licenses help
fx check-licenses help validate
```

### `validate` (default)

Run the full six-stage compliance audit across the checkout.

```bash
fx check-licenses validate [-fuchsia_dir <dir>] [-out_dir <dir>] \
  [-findings_file <path>] [-log_level <0|1|2>] [-files_in_readme_only]
```

-   **`-fuchsia_dir <dir>`**: Root of the Fuchsia checkout (default:
    `$FUCHSIA_DIR`).
-   **`-out_dir <dir>`**: Output directory for logs and `metrics.json` when
    `-log_level=2` (default: `/tmp/check-licenses`).
-   **`-findings_file <path>`**: Write structured JSON findings array for
    SHAC/Gerrit consumers.
-   **`-log_level <int>`**: `0` discards logs, `1` (default) logs to stdout,
    `2` logs to stdout plus `<out_dir>/logs` and `<out_dir>/metrics.json`.
-   **`-files_in_readme_only`**: Restrict boundary file inclusion to files
    explicitly listed in `README.fuchsia` (`License File`,
    `Generated Notice File`, `Non-License File`).

### `generate`

Run the pipeline scoped to an optional GN target (default `//:default`) and
optionally emit `NOTICE.txt` and `SPDX.json`.

```bash
fx check-licenses generate [-fuchsia_dir <dir>] [-build_dir <dir>] \
  [-out_dir <dir>] [-gn_path <path>] [-gen_project_file <path>] \
  [-output_license_file] [-overwrite_readme_files] [-verify_readmes] \
  [-log_level <0|1|2>] [gn_target]
```

-   **Active flags**:
    -   `-fuchsia_dir <dir>` (default: `$FUCHSIA_DIR`).
    -   `-build_dir <dir>` (default: `$FUCHSIA_BUILD_DIR`).
    -   `-out_dir <dir>` (default: `/tmp/check-licenses`).
    -   `-gn_path <path>` (default:
        `{FUCHSIA_DIR}/prebuilt/third_party/gn/{PLATFORM}/gn`).
    -   `-gen_project_file <path>` (default: `{BUILD_DIR}/project.json`).
    -   `-output_license_file` (default: `true`): Controls GN graph pruning and
        `NoticeRenderer` / `SpdxRenderer` execution (`NOTICE.txt`, `SPDX.json`).
    -   `-overwrite_readme_files` (default: `false`): Rewrites `README.fuchsia`
        and `NOTICE.fuchsia` files in place.
    -   `-verify_readmes` (default: `false`): Verifies `README.fuchsia` outputs
        against disk in dry-run mode without writing files (ignored when
        `-overwrite_readme_files=true`).
    -   `-log_level <int>` (default: `1`): `0` discards logs, `1` logs to
        stdout, `2` logs to stdout plus `<out_dir>/logs` and
        `<out_dir>/metrics.json`.
-   **Accepted but unused legacy flags**: `-config_file`, `-licenses_out_dir`,
    `-gen_intermediate_file`, `-check_urls`, `-run_analysis`, `-v2`.

### `fix`

Run the pipeline and automatically apply remediations across a subtree (default
`//`): updates `README.fuchsia` / `NOTICE.fuchsia`, inserts missing first-party
copyright headers, and writes policy exceptions / allowlist entries with a
placeholder `TODO` bug string (does not handle `AllProjectsMustHaveAReadme`).
Unreplaced `TODO` placeholders fail `validate` and SHAC. Any generated
`allowed_licenses/` entry or `AllLicenseTextsMustBeRecognized` /
`AllProjectsMustHaveALicense` exception requires OSRB approval (component
`1477857`) before uploading or submitting; never replace its placeholder with a
feature or bringup bug. When license or policy errors exist, prefer targeted
commands (`fx check-licenses copyright add`, `fx check-licenses project update`)
rather than `fix`.

```bash
fx check-licenses fix [-fuchsia_dir <dir>] [path]
```

-   **`-fuchsia_dir <dir>`**: Root of the Fuchsia checkout (default:
    `$FUCHSIA_DIR`).

### `classify`

Run the license classifier directly on a single file (threshold `0.8`), using
the same `PatternDirs` as the full pipeline (including any present vendor
pattern overlays).

```bash
fx check-licenses classify [-fuchsia_dir <dir>] <file_path>
```

-   **`-fuchsia_dir <dir>`**: Root of the Fuchsia checkout (default:
    `$FUCHSIA_DIR`).

## Project Subcommands (`project`)

Parent flag: `-fuchsia_dir <dir>` (default: `$FUCHSIA_DIR`).

### `project check`

Validate one or more files or directories incrementally (used by SHAC). Provide
at least one positional path or `-file-list`.

```bash
fx check-licenses project check [-fuchsia_dir <dir>] [-file-list <path>] \
  [-fast] [-format <text|json>] [-findings_file <path>] [files...]
```

-   **`-fuchsia_dir <dir>`**: Checkout root (inherits parent value or
    `$FUCHSIA_DIR`).
-   **`-file-list <path>`**: Newline-delimited list of paths to check.
-   **`-fast`**: Enables `FilesInReadmeOnly` pruning for faster incremental
    runs.
-   **`-format <text|json>`**: Output format (default: `text`).
-   **`-findings_file <path>`**: Write structured JSON findings to disk.

### `project info`

Print project ownership and metadata details for a single path.

```bash
fx check-licenses project info <path>
```

### `project list`

Discover and list projects under an optional directory (default: `FUCHSIA_DIR`).

```bash
fx check-licenses project list [dir]
```

### `project update`

Re-classify targeted projects and update their `README.fuchsia` and
consolidated `NOTICE.fuchsia` files. Provide at least one positional path or
`-file-list`.

```bash
fx check-licenses project update [-stdout] [-file-list <path>] [-fast] [paths...]
```

-   **`-stdout`**: Print generated `README.fuchsia` content to stdout instead
    of writing to disk.
-   **`-file-list <path>`**: Newline-delimited list of target paths.
-   **`-fast`**: Preserve existing declarations while updating targeted files.

## README Subcommands (`readme`)

Parent flag: `-fuchsia_dir <dir>` (default: `$FUCHSIA_DIR`). For direct field
editing (`get`, `set`, `add`), use `fx readme_fuchsia` instead.

### `readme format`

Format a single `README.fuchsia` file canonically via `//tools/readme_fuchsia`.

```bash
fx check-licenses readme format [-stdout] <file_path>
```

-   **`-stdout`**: Print formatted output without modifying the file on disk.

### `readme check`

Validate a single `README.fuchsia` file's schema, required fields, and
referenced file paths (honoring assembled policy exceptions). Note: does not
check byte-level formatting despite its usage message.

```bash
fx check-licenses readme check <file_path>
```

### `readme list`

List discovered `README.fuchsia` files across the checkout.

```bash
fx check-licenses readme list
```

## Copyright Subcommands (`copyright`)

Parent flag: `-fuchsia_dir <dir>` (default: `$FUCHSIA_DIR`).

### `copyright add`

Prepend a standard Fuchsia copyright header (using the current year, preserving
`#!` shebangs and line endings) to a source file.

```bash
fx check-licenses copyright add [-stdout] <file_path>
```

-   **`-stdout`**: Print the updated file to stdout without modifying disk.

### `copyright check`

Verify that one or more files carry a recognized copyright header. Returns exit
code `0` if all pass, `1` if any are missing a header, or `3` on I/O or
path-resolution errors.

```bash
fx check-licenses copyright check [-file-list <path>] [file_paths...]
```

-   **`-file-list <path>`**: Newline-delimited file paths to check (when set,
    positional arguments are ignored).

## Policy & Allowlist Subcommands (`policy`, `allowlist`)

Parent flag on both: `-fuchsia_dir <dir>` (default: `$FUCHSIA_DIR`). Flags for
`add` must appear **before** positional arguments; misplaced flags trigger a
reconstructed command suggestion.

### `policy add`

Append a bug-tracked policy exception entry, routed automatically via
`AssetRootFor` to the public or matching vendor overlay under
`assets/configs/policy_exceptions/<CHECK_NAME>/<project>.json`.
`AllLicenseTextsMustBeRecognized` and `AllProjectsMustHaveALicense` require
OSRB approval (component `1477857`) before running this command.

```bash
fx check-licenses policy add -bug <bug_id> [-desc <text>] <CHECK_NAME> <TARGET_PATH>
```

-   **`-bug <bug_id>`** (required): Tracking bug ID (must be an approved OSRB
    bug ID from component `1477857` for `AllLicenseTextsMustBeRecognized` and
    `AllProjectsMustHaveALicense`; placeholder values such as `BUG_ID`,
    `OSRB_BUG_ID`, and `TODO...` are rejected).
-   **`-desc <text>`**: Human explanation (default:
    `"Auto-generated exception"`).
-   **Valid `CHECK_NAME` values**: `AllLicenseTextsMustBeRecognized`,
    `AllLicenseTypesMustBeRecognized`,
    `AllFuchsiaAuthorSourceFilesMustHaveCopyrightHeaders`,
    `AllProjectsMustHaveALicense`, `AllProjectsMustHaveAReadme`.

### `allowlist add`

Append an OSRB-approved license allowlist entry under
`assets/configs/allowed_licenses/<Category>/<LICENSE_NAME>/<project>.json`.
You **must** obtain OSRB approval before running this command or creating any
file under `allowed_licenses/` (see
[OSRB Process](/docs/contribute/governance/policy/osrb-process.md) and the
[OSRB template](https://issuetracker.google.com/issues/new?component=1477857&template=1911599)).
Fails if `LICENSE_NAME` has no known category directory yet; do **not** bypass
this check by manually creating `<Category>/<LICENSE_NAME>/` prior to OSRB
approval.

```bash
fx check-licenses allowlist add -bug <osrb_bug_id> [-desc <text>] <LICENSE_NAME> <PROJECT_PATH>
```

-   **`-bug <osrb_bug_id>`** (required): Approved OSRB bug ID (Buganizer
    component `1477857`). General feature or bringup bugs are **not** valid, and
    placeholder values (`OSRB_BUG_ID`, `BUG_ID`, `TODO...`) are rejected.
-   **`-desc <text>`**: Human explanation summarizing the OSRB approval
    (default: `"Auto-generated allowlist entry"`).
