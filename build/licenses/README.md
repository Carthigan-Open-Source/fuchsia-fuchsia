# `build/licenses`

`//build/licenses` provides Fuchsia's GN build-time license declaration
templates (`license()`, `generated_licenses_spdx()`) and Python SPDX collector.
It walks GN `applicable_licenses` metadata for a target graph and emits a
deduplicated SPDX document covering shipped artifacts.

For repository-wide license scanning, text classification, copyright headers,
and policy exceptions, see [`//tools/check-licenses`](/tools/check-licenses/README.md).
For single-file `README.fuchsia` parsing, schema validation, and formatting, see
[`//tools/readme_fuchsia`](/tools/readme_fuchsia/README.md). For Bazel SDK
licensing rules (built around `@rules_license` `LicenseInfo` providers and
Fuchsia's license-collection aspect), see
[`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl`](/build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl).

## Using `build/licenses`

-   [User Overview & GN Usage (`docs/users/overview.md`)](docs/users/overview.md):
    Declaring `license()` targets, attaching `applicable_licenses`, using
    `fuchsia_license` and `no_license`, generating real vs. stub SPDX files
    (`generate_licenses_spdx_stubs`), and resolving collection errors.
-   **Quickstart**:

    ```gn
    import("//build/licenses/license.gni")

    license("my_pkg_license") {
      public_package_name = "My Package"
      license_files = [ "LICENSE" ]
    }
    ```

    ```gn
    import("//build/licenses/generated_licenses_spdx.gni")

    generated_licenses_spdx("my_product_spdx") {
      target = ":my_product"
      output = "${target_out_dir}/licenses.spdx.json"
      spdx_root_package_name = "My Product"
    }
    ```

## Developing `build/licenses`

-   [Engineering Guide (`AGENTS.md`)](AGENTS.md): Engineering principles, build
    and test commands, and complete documentation index.
-   [Ontology & Conceptual Model (`docs/ontology.md`)](docs/ontology.md):
    Canonical definitions for `License Target`, `Applicable Licenses`,
    `Third-Party Resource`, `Host Barrier`, `Sentinel License`,
    `Metadata File`, `SPDX Document`, and `Stub SPDX`.
-   [System Architecture (`docs/architecture.md`)](docs/architecture.md):
    `BUILDCONFIG.gn` metadata hooks, GN-to-Python collection flow,
    `python/readme_fuchsia.py` compatibility constraints, GN-to-Bazel bridge,
    and concern boundaries.
-   [Python Collector Guide (`python/README.md`)](python/README.md): Module
    inventory, `common_sources` / mypy conventions, CLI flags, and testing.
-   [PRD (`docs/designs/0000_prd.md`)](docs/designs/0000_prd.md): Product
    requirements, consumers, goals, and non-goals.
-   [Design Docs (`docs/designs/README.md`)](docs/designs/README.md): Conceptual
    design documents explaining non-trivial evolutions (*what* and *why*).
