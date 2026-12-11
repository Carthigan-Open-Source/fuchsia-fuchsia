# `build/licenses` System Architecture & File Guide

`//build/licenses` bridges GN target metadata to SPDX JSON documents via a
build-time Python collector. For canonical domain definitions, see
[Ontology & Conceptual Model](ontology.md).

## 1. System Overview & End-to-End Flow

1.  **Target declaration (`BUILDCONFIG.gn` & `license.gni`)**:
    -   [`license.gni`](../license.gni) defines `license(target_name)` wrapping
        `group_with_inputs` (`//build/group_with_inputs.gni`), forwarding
        optional `deps`, `testonly`, and `visibility` (for generated or staged
        `license_files`), and emitting GN metadata key `license`
        (`target_label`, `public_package_name`, `license_files`).
    -   [`//build/config/BUILDCONFIG.gn`](/build/config/BUILDCONFIG.gn) wraps
        the built-in GN target types (`action`, `action_foreach`, `copy`,
        `executable`, `generated_file`, `group`, `loadable_module`,
        `rust_library`, `rust_proc_macro`, `shared_library`, `source_set`,
        `static_library`). It appends toolchain-qualified `applicable_licenses`
        to `deps`, extracts `third_party_resources` (`sources`, `inputs`,
        `distribution_entries[].source`, and when `applicable_licenses` is
        empty, `cipd_prebuilts[].paths`, matching `*third_party*`,
        `*thirdparty*`, or `*prebuilt*` while excluding `root_build_dir/*`,
        `//build/prebuilt/*`, and `//prebuilt/tools/jiri/*`), emits metadata
        key `applicable_licenses`, and emits
        `applicable_licenses_host_barrier = []` when `is_host` is true.
2.  **Metadata collection (`generated_licenses_spdx.gni`)**:
    -   Defines GN build arg `generate_licenses_spdx_stubs = true`.
    -   When `_generate_stub` is true, `_generated_licenses_spdx_stub` writes a
        placeholder **SPDX-2.3** JSON via `generated_file` (note: `deps`,
        `testonly`, and `visibility` are not forwarded in the stub branch).
    -   When `_generate_stub` is false:
        -   Optionally creates `group("${target_name}.additional_licenses")`
            (forwarding `testonly`).
        -   Runs `generated_file("${target_name}.licenses_metadata")` with
            `data_keys = [ "license", "applicable_licenses" ]` and
            `walk_keys = [ "applicable_licenses_host_barrier" ]` (unless
            `include_host_tools = true`).
        -   Runs `python_action(target_name)` executing
            `//build/licenses/python:generated_licenses_spdx_tool(${host_toolchain})`
            (passing `--cipd-prebuilt-root` from
            `//build/prebuilt/cipd_prebuilt.gni`) to emit the SPDX JSON and
            Ninja depfile (`.d`).
        -   Both `${target_name}.licenses_metadata` and
            `python_action(target_name)` tag themselves with
            `applicable_licenses = [ "//build/licenses:no_license" ]`.
3.  **Python resolution & serialization (`python/`)**:
    -   [`generated_licenses_spdx_tool.py`](../python/generated_licenses_spdx_tool.py)
        wires `FileAccess` -> `ReadmesDB` -> `GnLicenseMetadataDB` ->
        `Collector` -> `SpdxWriter` (emitting **SPDX-2.2** JSON via shared
        `spdx_types.SpdxDocumentBuilder`) and writes the Ninja depfile via
        `//build/python/modules/depfile`.
    -   Note the minor version mismatch: real output uses `SPDX-2.2` while the
        stub emits `SPDX-2.3`.

## 2. Directory & File Inventory

-   **`BUILD.gn`**: Defines `license("fuchsia_license")`, `group("no_license")`,
    and `group("tests")` (hooked into `//build:tests`).
-   **`OWNERS`**: Shared licensing owners list (included by
    `//tools/check-licenses/OWNERS` and `//tools/readme_fuchsia/OWNERS`).
-   **`license.gni`**: `license()` GN template.
-   **`generated_licenses_spdx.gni`**: `generate_licenses_spdx_stubs` arg and
    `generated_licenses_spdx()` GN template.
-   **`python/`** ([`python/README.md`](../python/README.md)): Python host
    binary (`generated_licenses_spdx_tool`), core collector modules, unit tests,
    and `docs_contract_test.py`.
-   **`tests/`**: `BUILD.gn` defining `license_1`..`license_4`, nested
    `spdx_license` (`sub_package.spdx.json`), a dependency chain `qax` (default
    `Fuchsia` fallback via `applicable_licenses = []`) -> `baz` (file-scope
    `applicable_licenses`) -> `bar` -> `foo`,
    `generated_licenses_spdx("actual_spdx")` (`target = ":qax"`,
    `additional_licenses = [ ":license_4" ]`, `generate_stub = false`), and
    `golden_files("golden_test")` comparing its output against
    `golden.spdx.json`.

## 3. `python/readme_fuchsia.py` vs. `//tools/readme_fuchsia`

`//build/licenses/python/readme_fuchsia.py` is an intentionally lightweight,
independent Python parser used during GN builds so SPDX actions do not depend
on the Go binary. Keep these differences in mind when editing either tool:

-   **Virtual README lookup precedence**: Checks
    1.  `vendor/google/tools/check-licenses/assets/readmes/<dir>/README.fuchsia`
    2.  `tools/check-licenses/assets/readmes/<dir>/README.fuchsia`
    3.  `<dir>/README.fuchsia`
    walking upward until hitting a barrier directory name (`third_party`,
    `thirdparty`, `prebuilt`, `prebuilts`) or `//` (it still checks *at* the
    barrier directory before stopping).
-   **Supported directives (only 4, matched case-insensitively)**:
    -   `NAME`: Overwrites `package_name` (last wins).
    -   `LICENSE FILE`: **Single path per line** (no comma splitting!), resolved
        relative to the logical target directory. This is why
        `//tools/readme_fuchsia/formatter.go` prints repeated `License File:`
        lines instead of comma-separated values.
    -   `LICENSE FILE URL`: Attaches a custom URL to the immediately preceding
        `LICENSE FILE` (treated as a legacy ignored key in
        `//tools/readme_fuchsia`).
    -   `GENERATED NOTICE FILE`: Splits on commas and resolves each entry
        relative to the directory containing the `README.fuchsia` itself
        (supporting sibling `NOTICE.fuchsia` files next to Virtual READMEs).
-   **Unsupported features compared to `//tools/readme_fuchsia`**:
    -   No multi-block (`DEPENDENCY DIVIDER`) support or sub-project `Location`.
    -   No multiline continuation handling, directive aliases, `First Party`,
        `Non-License File`, `UnknownFields`, or schema/provenance validation.

## 4. GN-to-Bazel Bridge & Cross-Links

-   **`//build/bazel/bazel_action.gni`**: Generates
    `${target_name}.all_licenses_spdx` exposed via
    `@gn_targets//:all_licenses_spdx_json`.
-   **`//build/bazel/bazel_inputs.gni`**: Generates per-input
    `${target_name}.licenses_spdx` (`*.licenses.spdx.json`).
-   **`//build/bazel/licenses/BUILD.gn`**: Aggregates `//sdk:fuchsia_collection`
    into `all_bazel_inputs_licenses_spdx` (`debug_hints = true`) and exports it
    as `bazel_input_file("legacy_ninja_build_outputs_licenses_spdx")`.
-   **`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl`**: Bazel SDK
    entry point re-exporting the Bazel licensing rules (`fuchsia_licenses_collection`,
    `fuchsia_licenses_spdx`, `fuchsia_licenses_classification`,
    `fuchsia_licenses_notice`, `fuchsia_licenses_review`) built around
    `@rules_license` `LicenseInfo` providers and Fuchsia's license-collection
    aspect, with legacy `gather_licenses_info` aspect support on
    `fuchsia_licenses_spdx` (private implementation under
    `fuchsia/private/licenses/`, tests under
    `//build/bazel_sdk/tests/fuchsia/licenses/`).
-   **`//tools/cargo-gnaw`**: Generates `applicable_licenses` referencing
    `//build/licenses:fuchsia_license` for first-party / null-fork crates under
    `//third_party/rust_crates/BUILD.gn`.

## 5. Which Concerns Live Here vs. Elsewhere

-   **`//build/licenses` owns**:
    -   GN `license()` and `generated_licenses_spdx()` templates and sentinel
        targets (`fuchsia_license`, `no_license`).
    -   Build-time GN metadata deserialization, fallback license resolution,
        and SPDX-2.2 generation with Ninja depfiles.
-   **`//build/config/BUILDCONFIG.gn` owns**:
    -   Wrapping built-in GN target types to capture `applicable_licenses`,
        `third_party_resources`, and `applicable_licenses_host_barrier`.
-   **`//tools/check-licenses` owns**:
    -   Repository-wide scanning, license text classification, policy
        exceptions, allowlists, copyright headers, and `NOTICE.fuchsia`
        consolidation.
-   **`//tools/readme_fuchsia` owns**:
    -   Canonical `README.fuchsia` syntax, single-file schema validation,
        formatting, and `fx readme_fuchsia`.
-   **`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl` owns**:
    -   Bazel target-graph license collection, SPDX, classification, notice,
        and review packaging rules (and shared `spdx_types` Python library).

## 6. Testing

-   **Python host tests (`//build/licenses/python:host_tests(${host_toolchain})`)**:
    `collector_test`, `file_access_test`, `gn_label_test`,
    `gn_license_metadata_test`, `readme_fuchsia_test`, `spdx_writer_test`, and
    `docs_contract_test` (all run with `enable_mypy = true` by default).
-   **Build-time golden test (`//build/licenses/tests:golden_test`)**: Runs
    `generated_licenses_spdx` with `generate_stub = false` against a fixture
    target graph and verifies byte-level parity with `tests/golden.spdx.json`.
-   **Suite registration**: Both are aggregated in `//build/licenses:tests`,
    included by `//build:tests`.
