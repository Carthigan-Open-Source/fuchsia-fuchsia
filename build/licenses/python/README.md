# `python/` - GN SPDX Collector Package Guide

`//build/licenses/python` implements `generated_licenses_spdx_tool`, the host
Python binary invoked by `generated_licenses_spdx()` in
[`../generated_licenses_spdx.gni`](../generated_licenses_spdx.gni) when stub
generation is disabled. See [`docs/architecture.md`](../docs/architecture.md)
for overall system placement.

## Package Structure & Dependencies

All targets in [`BUILD.gn`](BUILD.gn) are gated by `if (is_host)`. Shared
library dependencies (`common_libraries`):
`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/tools/licenses:spdx_types` and
`//build/python/modules/depfile`.

-   **`generated_licenses_spdx_tool.py`**: CLI entrypoint orchestrating
    `FileAccess`, `ReadmesDB`, `GnLicenseMetadataDB`, `Collector`, `SpdxWriter`,
    and Ninja depfile output.
-   **`collector.py`**: `Collector`, frozen `CollectedLicense`, and the
    `CollectorErrorKind` enum implementing memoized target and resource license
    resolution (`applicable_licenses` -> `third_party/golibs` vendor scan ->
    `README.fuchsia` fallback -> default `//LICENSE`).
-   **`gn_label.py`**: Frozen `GnLabel` value type enforcing `//`-rooted
    normalized labels, `..` resolution, toolchain handling, classification
    predicates (`is_host_target`, `is_3rd_party`, `is_prebuilt`, `is_3p_golib`,
    `is_spdx_json_document`), and Code Search URL formatting.
-   **`gn_license_metadata.py`**: Deserializes `generated_file` JSON entries
    into `GnLicenseMetadata` (keyed by `"license_files"`) and
    `GnApplicableLicensesMetadata` (keyed by `"license_labels"`), rejects
    unknown shapes, enforces identical duplicates, rebases absolute source paths
    to `//`, and strips `license()` targets from `applicable_licenses_by_target`.
-   **`readme_fuchsia.py`**: Lightweight `ReadmesDB` and `Readme` parser
    (`Name`, `First Party`, `Location`, `DEPENDENCY DIVIDER`, comma-split
    `License File` and `Generated Notice File`, `License File URL`, and
    multiline field tracking) checking sorted `vendor/*/` virtual README
    overlays before public virtual READMEs and in-place files.
-   **`file_access.py`**: `FileAccess` wrapper recording every existing visited
    file/directory and writing Ninja depfiles via `depfile.DepFile`.
-   **`spdx_writer.py`**: Wraps `spdx_types.SpdxDocumentBuilder` to write
    SPDX-2.2 JSON with content-based `LicenseRef-<md5>` IDs, nested
    `.spdx.json` merging, and staged `cipd_prebuilt()` `crossRef` URL
    canonicalization. (Contains unused helper methods `_spdx_package_id` and
    `_spdx_license_ref`.)
-   **Tests**: `collector_test.py`, `file_access_test.py`, `gn_label_test.py`,
    `gn_license_metadata_test.py`, `readme_fuchsia_test.py`,
    `spdx_writer_test.py`, and `docs_contract_test.py`.

## Component Internals & Concerns

-   **No `python_library()` wrapper**: Modules import each other as top-level
    names (`from gn_label import GnLabel`) so tests can also run directly under
    `python3`. The collector unit test targets list `common_sources` instead
    (while `generated_licenses_spdx_tool` lists the files literally, and
    `docs_contract_test` is standalone).
-   **Literal `sources` list & mypy**: `generated_licenses_spdx_tool` writes
    its `sources` literally (instead of referencing `common_sources`) so the
    static type-checking coverage check in `//build/shac.star` sees every file.
    Both `python_binary` and `python_host_test` default `enable_mypy = true`.
-   **CLI flags (`generated_licenses_spdx_tool.py`)**:
    -   Required: `--generated-license-metadata`, `--fuchsia-source-path`,
        `--spdx-root-package-name`, `--spdx-output`, `--dep-file`.
    -   Optional: `--ignore-collection-errors`, `--include-host-tools`,
        `--debug-hints`, `--log-level` (default `"WARNING"`),
        `--cipd-prebuilt-root`.
-   **Exempt target prefixes**: `Collector` exempts targets under
    `//bundles/assembly/bazel_inputs/` and `//build/prebuilt` (their underlying
    files are checked via `third_party_resources`), and exempts third-party
    `group` targets with no unlicensed resources.
-   **Error truncation & exit code**: `Collector.log_errors()` truncates each
    error kind at 100 lines. Non-ignored errors log a full report and return
    `-1`.

## Which Concerns Live Here vs. Elsewhere

-   **GN metadata loading, fallback license discovery, depfile tracking, and
    SPDX-2.2 serialization live here**.
-   **GN target wrappers live in `//build/config/BUILDCONFIG.gn`**; GN templates
    live in `//build/licenses/{license,generated_licenses_spdx}.gni`.
-   **Shared SPDX document data types live in
    `//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/tools/licenses:spdx_types`**.

## Testing

```bash
fx test --host //build/licenses/python
```

Direct standalone execution (requires `spdx_types` and `depfile` on `PYTHONPATH`
for tests importing them; `docs_contract_test.py` uses stdlib only):

```bash
./scripts/fuchsia-vendored-python build/licenses/python/docs_contract_test.py
```
