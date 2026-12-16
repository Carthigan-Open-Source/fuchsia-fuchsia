# Testing Metadata (`//tools/testing_metadata`)

`testing_metadata` is a host build tool that validates every `TESTING.json5`
file in the Fuchsia source tree and compiles them into a single aggregated
`testing_metadata.json` file in the build output directory.

For the user-facing `TESTING.json5` specification and authoring examples, see
`//docs/development/testing/test_metadata.md`.

## How it works (overview)

Think of `TESTING.json5` files as per-directory notes placed throughout the
source tree:

- `coverage` assigns coverage categories, subcategories, and tags to a
  directory and its subdirectories.
- `presubmit` declares which tests must run in presubmit when files change and
  which team owns them.

During the build, `//tools/testing_metadata` scans the tree once, checks every
file for syntax, schema, and semantic errors, resolves defaults and relative
paths/labels, computes inherited configuration for every directory, and writes
one normalized lookup table (`testing_metadata.json`) plus a Ninja depfile
(`testing_metadata.json.d`).

```text
TESTING.json5 files across the tree
        │
        ▼
  1. Walk & parse        (src/main.rs + testing_input.schema.json)
        │  Ignore top-level dot-dirs, out/, prebuilt/, third_party/.
        │  Parse JSON5 and validate every file against the input schema.
        ▼
  2. Resolve & validate  (src/presubmit.rs)
        │  Apply defaults, resolve relative `paths` globs, labels, and recursive
        │  Bazel patterns (`...`) to //... and require an owning team.
        ▼
  3. Inherit down tree   (src/main.rs + src/presubmit.rs)
        │  For every directory, walk ancestors root -> dir to merge
        │  coverage and presubmit config (resetting tests on inherit_tests: false).
        ▼
  4. Emit output         (testing_metadata.json + testing_metadata.json.d)
           Conforms to testing_metadata.schema.json.
```

## Architecture

| File | Role |
| --- | --- |
| [testing_input.schema.json](testing_input.schema.json) | JSON Schema (Draft 07) defining valid `TESTING.json5` syntax, allowed fields, glob patterns, and target label format. |
| [src/main.rs](src/main.rs) | CLI entry point and coordinator: walks the Fuchsia tree, parses JSON5, runs input schema validation, delegates presubmit resolution, computes inherited per-directory metadata, and writes `testing_metadata.json` and the Ninja depfile. |
| [src/presubmit.rs](src/presubmit.rs) | Presubmit domain logic: data types, default constants (`**` and `**/*.md`, `**/OWNERS`, `**/TESTING.json5`), glob/target validation and canonicalization, owning-team lookup, and per-directory test inheritance. |
| [testing_metadata.schema.json](testing_metadata.schema.json) | JSON Schema for the generated `testing_metadata.json` output, validated in unit tests. |

### Output structure & inheritance

Rather than duplicating full presubmit test definitions across thousands of
subdirectories, `testing_metadata.json` separates test declarations from
directory lookups:

- Top-level `presubmit_tests` holds every resolved test entry once (with
  `declared_in_directory`, `team`, `paths`, `external_paths`, `exclude_paths`,
  and `targets`).
- Each directory entry under `metadata["<dir>"].presubmit` stores its effective
  `team` (from the nearest ancestor that sets one) and `tests`, a list of
  integer indices into `presubmit_tests`.

For example, given `//TESTING.json5` (`team: "root-team"`),
`//src/TESTING.json5` (declaring test `#0`), `//src/wlan/TESTING.json5`
(`team: "wlan"`, declaring test `#1`), and `//src/wlan/isolated/TESTING.json5`
(`inherit_tests: false`, declaring test `#2`):

- `metadata["src/wlan/lib"].presubmit` → `{ team: "wlan", tests: [0, 1] }`
  (inherits from ancestors)
- `metadata["src/wlan/isolated"].presubmit` → `{ team: "wlan", tests: [2] }`
  (resets inherited tests, keeps inherited team)

## Validation checks

All errors across all `TESTING.json5` files are collected and reported together
so authors see every issue in a single build failure.

| Stage | Where enforced | Applies to | Check | Examples rejected |
| --- | --- | --- | --- | --- |
| JSON5 parse | `src/main.rs` (`serde_json5`) | All `TESTING.json5` | File must be valid JSON5 syntax. | Syntax errors, trailing garbage, malformed objects |
| Input schema | `testing_input.schema.json` | Top-level object | Only `coverage` and `presubmit` properties are allowed (`additionalProperties: false`). | `{ teams: [...] }`, unknown top-level keys |
| Input schema | `testing_input.schema.json` | `coverage` | `category` and `subcategory` are strings, `tags` is an array of strings, `inherit_tags` is a boolean; no unknown fields. | `category: 123`, unknown keys under `coverage` |
| Input schema | `testing_input.schema.json` | `presubmit` | `team` is a non-empty string (`minLength: 1`), `inherit_tests` is a boolean, `tests` is an array of `presubmitTest`; no unknown fields. | `team: ""`, `inherit: true` |
| Input schema | `testing_input.schema.json` | `presubmit.tests[]` | `targets` is required, non-empty (`minItems: 1`), and unique (`uniqueItems: true`); `paths` (if set) is non-empty and unique; `external_paths` and `exclude_paths` are unique; no unknown fields. | Missing `targets`, `targets: []`, `paths: []`, duplicate entries, unsupported fields like `environments` |
| Input schema + Rust | `testing_input.schema.json` (`relativeGlob`), `src/presubmit.rs` (`validate_glob`) | `paths[]`, relative `exclude_paths[]` | Must be relative (no leading `/`), have non-empty slash-separated segments (no `//` or trailing `/`), and contain no `.` or `..` path components. | `//a/**`, `/a/**`, `../**`, `./**`, `a/./b`, `a//b`, `a/` |
| Input schema + Rust | `testing_input.schema.json` (`absoluteGlob`), `src/presubmit.rs` (`validate_glob`) | `external_paths[]`, absolute `exclude_paths[]` | Must start with `//` (not `///`), have non-empty slash-separated segments (no internal `//` or trailing `/`), and contain no `.` or `..` path components. | `a/**`, `//`, `///vendor/**`, `//./vendor/**`, `//../a`, `//a//b`, `//a/` |
| Input schema + Rust | `testing_input.schema.json` (`targetLabel`, `recursiveTargetPattern`), `src/presubmit.rs` (`resolve_target`) | `targets[]` | Must be either a valid GN/Bazel label (absolute `//path:name`, `//path`, `//:name`, or relative with a required colon `:name` / `subdir:name`) or a recursive Bazel pattern (`...`, `subdir/...`, `//...`, `//path/...`): no toolchain suffix `(…)`, no whitespace, no leading `@` / `//@` repo prefix, no `///` extra leading slashes, no empty path segments (`//` or trailing `/`), no multiple colons, no `.` or `..` segments, and `...` only as a trailing wildcard. | `lib`, `a/b`, `//a:b(//toolchain:x)`, `@@//a:b`, `@repo//a:b`, `//@a:b`, `//`, `a:`, `:`, `//:`, `///foo:bar`, `///:tests`, `//a//b:c`, `//a:b:c`, `//a/`, `../a:b`, `//a/..:b`, `..:b`, `:../foo`, `//a:../foo`, `:..`, `./foo:tests`, `//./foo:tests`, `.`, `///...`, `//a/.../...`, `//a/...:b`, `//a:...`, `:...` |
| Semantic | `src/presubmit.rs` (`effective_team`) | `presubmit.tests` | Any directory declaring non-empty `presubmit.tests` must have an owning `presubmit.team` set locally or inherited from an ancestor. | `presubmit: { tests: [{ targets: [":t"] }] }` with no `team` in directory or ancestors |
| Semantic | `src/presubmit.rs` (`validate_glob`) | `paths[]`, `external_paths[]`, `exclude_paths[]` | Every glob must parse cleanly with the Rust `glob` crate (`glob::Pattern::new`). | `src/a**` (`**` not a standalone path component), unclosed `[` |
| Unit tests | `src/main.rs` (`tests::run`) | Generated output | Test harness validates serialized `testing_metadata.json` against `testing_metadata.schema.json`. | Any drift between Rust output structs and `testing_metadata.schema.json` |

### Out of scope (not checked by this tool)

- Verifying that `targets` labels exist in the build graph or in `tests.json`
  (done across builds in downstream presubmit checks).
- Expanding GN `group()` targets or recursive Bazel patterns (`...`) to leaf
  tests.
- Checking whether `paths` / `external_paths` / `exclude_paths` globs match at
  least one file in the tree.
- Mapping `presubmit.team` names to out-of-band team configuration or contacts.
- Semantic checks on `coverage` fields beyond JSON Schema validation.

## Building and testing

Run the unit tests with Bazel:

```sh
fx bazel test --config=host //tools/testing_metadata:testing_metadata_bin_test
```

Build the tool and validate all `TESTING.json5` files in the current tree:

```sh
fx build //tools/testing_metadata
```
