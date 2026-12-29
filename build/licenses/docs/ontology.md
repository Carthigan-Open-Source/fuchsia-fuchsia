# `build/licenses` Ontology & Conceptual Model

`//build/licenses` collects open-source attribution data from the GN build
graph and emits SPDX JSON documents describing only the targets and resources
that contribute to a build output. This document defines its core **conceptual
ontology** across eight primary concepts: **License Target**,
**Applicable Licenses**, **Third-Party Resource**, **Host Barrier**,
**Sentinel License**, **Metadata File**, **SPDX Document**, and **Stub SPDX**.

For current GN template parameters and Python module wiring, see
[System Architecture](architecture.md).

## 1. Conceptual Integrity Principle

-   **Concepts outlive implementations**: GN metadata key layouts, Python helper
    modules, and SPDX schema versions evolve over time. Implementation details
    may change freely while these domain concepts keep unambiguous meaning.
-   **Explicit evolution and coherence**: When a core concept or invariant
    genuinely changes, update this document first, then audit
    [`architecture.md`](architecture.md), [`users/overview.md`](users/overview.md),
    and sibling tooling (`//tools/check-licenses`, `//tools/readme_fuchsia`,
    `//build/bazel/licenses`) for coherence.

## 2. Core Ontology at a Glance

-   **License Target**: A GN `license()` target binding a human-facing
    `public_package_name` to one or more license text or `.spdx.json` files.
-   **Applicable Licenses**: The metadata list (`applicable_licenses`) attached
    to a GN target declaring which License Targets govern it.
-   **Third-Party Resource**: A file referenced by a GN target (`sources`,
    `inputs`, `distribution_entries`, or `cipd_prebuilts` when
    `applicable_licenses` is empty) whose path matches third-party or prebuilt
    patterns and therefore requires license coverage.
-   **Host Barrier**: A GN metadata `walk_keys` marker
    (`applicable_licenses_host_barrier`) that stops license walks from pulling
    build-only host tools into target-image SPDX documents.
-   **Sentinel License**: A special well-known target in `//build/licenses`
    (`fuchsia_license` or `no_license`) representing first-party Fuchsia code
    or an explicit no-license exemption.
-   **Metadata File**: A `README.fuchsia` file (virtual overlay or in-place)
    used as a fallback license source when a third-party GN target omits
    explicit `applicable_licenses`.
-   **SPDX Document**: A JSON bill of materials containing deduplicated license
    texts, package entries, and `CONTAINS` relationships (potentially merging
    nested `.spdx.json` inputs).
-   **Stub SPDX**: A fast placeholder SPDX JSON emitted when
    `generate_licenses_spdx_stubs = true` so routine developer builds avoid
    full metadata collection.

## 3. Core Concepts in Detail

### 3.1 License Target

-   **Definition**: A GN target declared with `license()` wrapping
    `group_with_inputs` to declare `public_package_name` and `license_files`.
-   **Conceptual properties**:
    -   Emits GN metadata under the `license` key (toolchain-qualified label,
        package name, and file list).
    -   `license_files` may list plain license text files or nested
        `.spdx.json` documents (which merge recursively during serialization).
-   **What a License Target is NOT**:
    -   Not a buildable artifact or runtime package.
    -   Not a Bazel `@rules_license` rule (though it fills the analogous role
        in GN).
-   **Examples**:
    -   `//build/licenses:fuchsia_license` (`public_package_name = "Fuchsia"`,
        `license_files = [ "//LICENSE" ]`).

### 3.2 Applicable Licenses

-   **Definition**: The optional `applicable_licenses` list accepted by the
    built-in GN target wrappers in `//build/config/BUILDCONFIG.gn`.
-   **Conceptual properties**:
    -   Qualifies each referenced License Target with the current toolchain,
        appends it to `deps`, and emits metadata under `applicable_licenses`.
    -   Can also be set at file scope in a `BUILD.gn` and inherited by targets
        (custom GN templates must forward `applicable_licenses` explicitly).
-   **What Applicable Licenses is NOT**:
    -   Not automatically propagated through custom GN templates unless they
        call `forward_variables_from(invoker, ["applicable_licenses"])`.
-   **Examples**:
    -   `applicable_licenses = [ ":my_pkg_license" ]`.

### 3.3 Third-Party Resource

-   **Definition**: A source, input, distribution entry, or (when
    `applicable_licenses` is empty) CIPD prebuilt file collected by
    `BUILDCONFIG.gn` whose path matches `*third_party*`, `*thirdparty*`, or
    `*prebuilt*` (excluding `root_build_dir/*`, `//build/prebuilt/*`, and
    `//prebuilt/tools/jiri/*`).
-   **Conceptual properties**:
    -   Ensures third-party or prebuilt files referenced directly by a
        first-party target still receive license attribution.
    -   Recursively scanned during collection alongside the owning target.
-   **What a Third-Party Resource is NOT**:
    -   Not a generated build output inside `root_build_dir`.
-   **Examples**:
    -   A prebuilt firmware blob included via `distribution_entries` in a
        first-party assembly target.

### 3.4 Host Barrier

-   **Definition**: The `applicable_licenses_host_barrier = []` GN metadata
    entry emitted automatically when `is_host` is true (and manually by select
    assembly/validator templates).
-   **Conceptual properties**:
    -   Used as `walk_keys` by `generated_licenses_spdx` when
        `include_host_tools` is false so compilers and host build scripts do
        not pollute shipped product SPDX notices.
    -   Bypassed when `include_host_tools = true`.
-   **What a Host Barrier is NOT**:
    -   Not an exemption for third-party code shipped inside host SDK tools
        when building with `include_host_tools = true`.
-   **Examples**:
    -   A Rust proc-macro or host code generator executed during compilation.

### 3.5 Sentinel License

-   **Definition**: A canonical shared target in `//build/licenses/BUILD.gn`:
    -   `//build/licenses:fuchsia_license`: Ordinary `license()` target for
        first-party Fuchsia code (for example, generated by `cargo-gnaw` for
        in-tree crates).
    -   `//build/licenses:no_license`: Empty `group()` explicitly ignored by
        the Python collector (matched ignoring toolchain).
-   **Conceptual properties**:
    -   `no_license` suppresses collection errors on targets wrongly classified
        as third-party (such as private code under legacy `third_party/` paths
        or `generated_licenses_spdx`'s own internal metadata actions).
-   **What a Sentinel License is NOT**:
    -   Not a substitute for a real license on shipped open-source code.
-   **Examples**:
    -   `applicable_licenses = [ "//build/licenses:no_license" ]`.

### 3.6 Metadata File

-   **Definition**: A `README.fuchsia` file resolved via `ReadmesDB` (checking
    sorted `vendor/*/tools/check-licenses/assets/readmes/` overlays, then
    `tools/check-licenses/assets/readmes/`, then in-place) as a fallback when a
    third-party target has no `applicable_licenses`.
-   **Conceptual properties**:
    -   Walks upward from the target's directory until reaching a barrier
        directory name (`third_party`, `thirdparty`, `prebuilt`, `prebuilts`)
        or `//`.
    -   Parsed minimally across `DEPENDENCY DIVIDER` blocks (`Name`,
        `First Party`, `Location`, comma-split `License File` and
        `Generated Notice File`, optional `License File URL`, and multiline
        block skipping).
-   **What a Metadata File is NOT**:
    -   Not a full `//tools/readme_fuchsia` schema/provenance validator; see
        [`architecture.md`](architecture.md) for exact differences.
-   **Examples**:
    -   `tools/check-licenses/assets/readmes/prebuilt/<pkg>/README.fuchsia`.

### 3.7 SPDX Document

-   **Definition**: The JSON attribution output written by `spdx_writer.py`
    using shared `spdx_types.SpdxDocumentBuilder` (SPDX-2.2).
-   **Conceptual properties**:
    -   Deduplicates extracted licenses (from both plain files and nested
        `.spdx.json` documents) using `LicenseRef-<md5>` identifiers derived
        from stripped package/license name and text.
    -   Combines multiple licenses on a package with sorted `" AND "`
        expressions and merges nested `.spdx.json` documents via `CONTAINS`
        relationships under their declaring `license()` package (which is
        itself contained by the root package).
-   **What an SPDX Document is NOT**:
    -   Not a human-formatted `NOTICE.txt` (notice rendering is handled
        downstream by Bazel SDK rules or `//tools/check-licenses`).
-   **Examples**:
    -   `build/licenses/tests/golden.spdx.json`.

### 3.8 Stub SPDX

-   **Definition**: A minimal placeholder JSON document (SPDX-2.3) emitted by
    `generated_file` when `generate_stub` (defaulting to the GN arg
    `generate_licenses_spdx_stubs = true`) is enabled.
-   **Conceptual properties**:
    -   Avoids running the metadata walk and Python collector during normal
        engineering builds; instructs callers to set
        `generate_licenses_spdx_stubs = false` for real release output.
-   **What a Stub SPDX is NOT**:
    -   Not legally usable attribution data for shipped releases.
-   **Examples**:
    -   Default output of `generated_licenses_spdx` when neither `args.gn` nor
        the target overrides stub generation.

## 4. How the Eight Concepts Fit Together

1.  GN targets declare **License Targets** and attach them via
    **Applicable Licenses** (or **Sentinel Licenses**); `BUILDCONFIG.gn`
    records both plus **Third-Party Resources** and **Host Barriers**.
2.  `generated_licenses_spdx` either emits a **Stub SPDX** or runs a GN
    metadata walk stopping at **Host Barriers**.
3.  The Python collector resolves each target's licenses (falling back to Go
    vendor license discovery or a **Metadata File**), flags gaps as typed
    errors, and serializes a deduplicated **SPDX Document** with a Ninja
    depfile.
