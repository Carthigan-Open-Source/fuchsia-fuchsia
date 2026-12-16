# `fx readme_fuchsia` CLI User Guide

`fx readme_fuchsia` validates, formats, queries, and edits `README.fuchsia`
third-party metadata files from the command line. For the full specification of
`README.fuchsia` directives and Fuchsia third-party licensing policy, see
[`//docs/development/source_code/third-party-metadata.md`](/docs/development/source_code/third-party-metadata.md).

## Building the Tool

`fx readme_fuchsia` runs the host binary built from `//tools/readme_fuchsia`.
Build it once (or after modifying the tool):

```bash
fx build --host //tools/readme_fuchsia:readme_fuchsia
```

## Path Resolution

Every command that accepts a `<path/to/README.fuchsia>` argument supports both:

-   **Filesystem paths**: Relative to the current working directory or absolute
    (for example, `third_party/zlib/README.fuchsia`). Commands that default the
    file path (`format`, `get`, `set`, `add`) use `./README.fuchsia` when
    omitted.
-   **Fuchsia repo-relative paths**: Prefixed with `//` (for example,
    `//third_party/zlib/README.fuchsia`), resolved relative to `$FUCHSIA_DIR`.

## Commands

### `validate`

Parse and validate a `README.fuchsia` file against required directives, allowed
values, unknown fields, and referenced file paths on disk.

```bash
fx readme_fuchsia validate [--project-root <dir>] [--allow-missing-license] \
  [--findings-file <path>] <path/to/README.fuchsia>
```

-   **`--project-root <dir>`**: Override the physical directory used to verify
    relative `License File`, `Non-License File`, and sub-project `Location`
    paths. When omitted, `readme_fuchsia` uses the file's directory (or maps
    centralized `tools/check-licenses/assets/readmes/<logical-path>/` virtual
    READMEs to `$FUCHSIA_DIR/<logical-path>`).
-   **`--allow-missing-license`**: Suppress errors for missing `License` and
    `License File` directives.
-   **`--findings-file <path>`** (alias `--findings_file`): Write structured
    JSON validation findings (used by SHAC) to `<path>` in addition to printing
    human-readable errors to stderr.

### `format`

Rewrite a `README.fuchsia` file into canonical directive order, whitespace,
deduplicated sorted lists, and 2-space-indented multiline blocks. Unrecognized
fields (`UnknownFields`) are preserved rather than deleted, but `#` comment
lines and legacy ignored directives (`License Type`, `License File URL`,
`License Reference`, `Non-License File Explanation`, `Notes`, `Source File`) are
dropped on rewrite (including by `set` and `add`, which reformat the file). Note
that `License File URL` is still used by a few files under
`tools/check-licenses/assets/readmes/` and read by
`//build/licenses/python/readme_fuchsia.py`.

```bash
fx readme_fuchsia format [--stdout] [path/to/README.fuchsia]
```

-   **`--stdout`**: Print the formatted result to stdout without modifying the
    file on disk.

### `get`

Print the value of a directive (by canonical key, alias, or unknown field key)
from a project block. List directives print comma-separated values.

```bash
fx readme_fuchsia get [--block <index|name>] <field> [path/to/README.fuchsia]
```

-   **`--block <index|name>`**: Select a block in a multi-project file by
    0-based index (for example, `--block=1`) or case-insensitive project `Name`
    (defaults to block `0`).
-   **Case sensitivity and shell quoting (`get`, `set`, `add`)**: `<field>` is
    matched **case-sensitively** against canonical directives and aliases
    (unlike the general case-insensitive note in `third-party-metadata.md`).
    Always quote multi-word directive names in the shell so the extra words are
    not parsed as `<value>` and `[path/to/README.fuchsia]` (for example,
    omitting quotes in `set License File LICENSE` would overwrite `LICENSE`):

    ```bash
    fx readme_fuchsia get "License File" third_party/zlib/README.fuchsia
    fx readme_fuchsia set "License File" LICENSE third_party/foo/README.fuchsia
    fx readme_fuchsia add --block=1 "License File" NOTICE third_party/foo/README.fuchsia
    ```

### `set`

Set or overwrite a directive value in a project block, creating the file (and
parent directories) or appending a new block if needed, then canonically
formatting the file.

```bash
fx readme_fuchsia set [--block <index|name>] <field> <value> [path/to/README.fuchsia]
```

-   For list directives (`License`, `License File`, `Generated Notice File`,
    `Non-License File`), comma-separated items in `<value>` are split,
    deduplicated, and sorted.
-   Passing `--block=<next-index>` or a new `--block=<project-name>` appends a
    new block separated by `DEPENDENCY DIVIDER`.

### `add`

Append a value to a directive without overwriting existing list items or
multiline text.

```bash
fx readme_fuchsia add [--block <index|name>] <field> <value> [path/to/README.fuchsia]
```

-   **List directives**: Splits `<value>` on commas, merges with existing
    entries, deduplicates, and sorts.
-   **Multiline directives**: Appends `<value>` on a new line.
-   **Scalar directives**: Succeeds when empty or identical to the existing
    value; returns an error if a different value is already set.

### `help`

Print usage and available subcommands:

```bash
fx readme_fuchsia help
```

## Policy Exceptions for Missing Licenses

If a third-party project legitimately has no license file, omit `License` and
`License File` from `README.fuchsia` and register an explicit
`AllProjectsMustHaveALicense` exception instead of inserting placeholder text:

```bash
fx check-licenses policy add -bug <BUG_ID> AllProjectsMustHaveALicense <project_path>
```

`fx readme_fuchsia validate` honors registered `AllProjectsMustHaveALicense`
exceptions automatically.

## Starting a New File

Copy [`README.fuchsia.template`](../../README.fuchsia.template) as a starting
point, fill in the required directives, then verify with:

```bash
fx readme_fuchsia format <path/to/README.fuchsia>
fx readme_fuchsia validate <path/to/README.fuchsia>
```
