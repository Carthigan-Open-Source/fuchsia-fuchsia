# `check-licenses` Ontology & Conceptual Model

`check-licenses` audits Fuchsia's source tree for open-source license
compliance, copyright-header coverage, and accurate project metadata. This
document defines its core **conceptual ontology** across eleven primary
concepts: **Project**, **Barrier**, **Skip Rule**, **Metadata Source**,
**Virtual README**, **License Pattern**, **License Match**,
**License Allowlist**, **Policy Exception**, **Compliance Error**, and
**Asset Overlay**.

These definitions capture the enduring domain model independent of Go packages,
CLI flags, or JSON file layouts. For how the current codebase implements these
concepts, see [System Architecture](architecture.md).

## 1. Conceptual Integrity Principle

-   **Concepts outlive implementations**: Stage concurrency, classifier engines,
    and file layouts evolve over time. Implementation details may change freely
    as long as the domain concepts defined here keep unambiguous meaning.
-   **Explicit evolution and coherence**: When a core concept or invariant
    genuinely changes, update this document first, then audit
    [`architecture.md`](architecture.md), [`users/cli.md`](users/cli.md),
    [`extending/index.md`](extending/index.md), and sibling tools
    (`//tools/readme_fuchsia`, `//build/licenses`) for coherence.

## 2. Core Ontology at a Glance

-   **Project**: A directory subtree governed as one logical ownership and
    licensing unit (either first-party or third-party).
-   **Barrier**: A directory boundary that prevents nested subdirectories from
    inheriting a parent Project's metadata or license.
-   **Skip Rule**: A path-prefix or directory-name exclusion that removes files
    or trees from discovery entirely.
-   **Metadata Source**: A file (`README.fuchsia` or fallback ecosystem manifest
    such as `Cargo.toml`, `go.mod`, or `pubspec.yaml`) declaring a Project's
    identity and license files.
-   **Virtual README**: An out-of-tree `README.fuchsia` stored under an
    overlay's `assets/readmes/<logical-path>/` tree when a directory cannot
    carry one in place.
-   **License Pattern**: A plain-text reference snippet stored under
    `assets/patterns/<MatchType>/<SPDXID>/` used to classify license text.
-   **License Match**: A detected occurrence of a License Pattern (with SPDX ID,
    match type, line range, and matched text) inside a file.
-   **License Allowlist**: A bug-tracked grant permitting a specific
    non-default-approved SPDX license in listed Project or file paths.
-   **Policy Exception**: A bug-tracked exemption waiving a named compliance
    policy check for listed Project or file paths.
-   **Compliance Error**: A structured violation of a compliance rule emitted by
    validation (and serialized as a JSON `Finding` for SHAC presubmit).
-   **Asset Overlay**: A repository-scoped `assets/` tree contributing configs,
    patterns, and Virtual READMEs that merge into the assembled configuration.

## 3. Core Concepts in Detail

### 3.1 Project

-   **Definition**: A logical unit of code rooted at a repository directory
    (`RootPath`) owning a set of files, an optional Metadata Source, and zero or
    more classified license matches.
-   **Conceptual properties**:
    -   Classified as **first-party** (`First Party: yes`, such as the root
        Fuchsia project) or **third-party** (requires explicit license metadata
        and approved license patterns).
    -   May carry a privacy classification (`IsPrivate`) derived from Jiri
        manifest provenance so generated configs route to a private overlay
        rather than public `fuchsia.git`.
    -   A single multi-block `README.fuchsia` (using `DEPENDENCY DIVIDER` and
        `Location`) can define nested sub-projects sharing one physical file.
-   **What a Project is NOT**:
    -   Not a GN or Bazel build target (one Project often contains many targets,
        and some targets span files from multiple Projects).
    -   Not necessarily a standalone Git repository (vendored subdirectories can
        be distinct Projects).
-   **Examples**:
    -   The root Fuchsia Project (`First Party: yes`, rooted at `FUCHSIA_DIR`).
    -   `third_party/zlib` with its in-place `README.fuchsia`.

### 3.2 Barrier

-   **Definition**: A configured container directory across which Project
    inheritance stops.
-   **Conceptual properties**:
    -   Without a Barrier, files inside a subdirectory belong to the nearest
        ancestor Project (ultimately the root Fuchsia Project).
    -   Beneath a Barrier, each immediate child directory starts a distinct
        Project boundary unless listed as a Barrier exception container (which
        pushes the boundary down one level, such as ecosystem crate mirrors).
-   **What a Barrier is NOT**:
    -   Not a Skip Rule; files beneath a Barrier are still discovered,
        classified, and validated.
    -   Not itself a third-party Project container that owns all children.
-   **Examples**:
    -   `third_party` (so `third_party/foo` cannot silently inherit Fuchsia's
        root first-party license).
    -   `prebuilt` (so each prebuilt package requires its own Virtual README).

### 3.3 Skip Rule

-   **Definition**: A configuration rule excluding matching paths or directory
    basenames from Stage 1 discovery.
-   **Conceptual properties**:
    -   Scoped either to exact repo-relative prefixes (`paths`) or to matching
        path components anywhere in the tree (`skipAnywhere`).
    -   Hidden dot-prefixed files and directories are always skipped
        automatically alongside configured Skip Rules.
-   **What a Skip Rule is NOT**:
    -   Not a Policy Exception; skipped paths never reach boundary grouping,
        classification, or validation at all.
-   **Examples**:
    -   Skipping `out/` build outputs or `tools/check-licenses/assets` itself so
        classifier pattern texts are not mistaken for project licenses.

### 3.4 Metadata Source

-   **Definition**: The authoritative declaration describing a Project's name,
    upstream provenance, license files, generated notice files, and non-license
    files.
-   **Conceptual properties**:
    -   `README.fuchsia` (in-place or Virtual README) is primary.
    -   Ecosystem manifests (`Cargo.toml`, `go.mod`, `pubspec.yaml`) act as
        fallback boundary sources when no `README.fuchsia` covers a directory.
    -   A `Non-License File` entry explicitly tells classification to ignore a
        file whose name or text looks like a license.
-   **What a Metadata Source is NOT**:
    -   Not the license text itself (`LICENSE`, `COPYING`, or `NOTICE`).
    -   Not a GN `license()` target or Bazel `@rules_license` rule.
-   **Examples**:
    -   `third_party/foo/README.fuchsia`.
    -   `third_party/golibs/go.mod` yielding synthetic sub-project entries.

### 3.5 Virtual README

-   **Definition**: A `README.fuchsia` stored outside the directory it governs,
    at `<overlay>/assets/readmes/<logical-path>/README.fuchsia`.
-   **Conceptual properties**:
    -   Takes precedence over an in-place `README.fuchsia` at the same logical
        path when both exist.
    -   Later Asset Overlays in `config.json` override earlier Virtual READMEs
        at the same logical path.
    -   May co-locate a sibling `Generated Notice File` (such as
        `NOTICE.fuchsia`) for read-only or externally fetched prebuilt trees.
-   **What a Virtual README is NOT**:
    -   Not a separate file format; it uses the exact same `README.fuchsia`
        schema defined by `//tools/readme_fuchsia`.
-   **Examples**:
    -   `tools/check-licenses/assets/readmes/README.fuchsia` (the root Fuchsia
        metadata file).
    -   `tools/check-licenses/assets/readmes/prebuilt/<pkg>/README.fuchsia`.

### 3.6 License Pattern

-   **Definition**: A plain-text reference snippet organized under
    `assets/patterns/<MatchType>/<SPDXID>/<variant>.txt` consumed by the license
    classifier engine.
-   **Conceptual properties**:
    -   `<MatchType>` encodes the default policy tier (auto-approved categories
        such as `Approved`, `Permissive`, `Notice`, `Unencumbered` vs.
        allowlist-gated categories such as `Exception`, `Reciprocal`,
        `Restricted`, or vendor `Proprietary`).
    -   Underscore-prefixed categories (`_Choice`, `_Header`, `_Supplement`) are
        internal classifier helper texts filtered out before reporting matches.
-   **What a License Pattern is NOT**:
    -   Not a License Allowlist entry; adding a pattern teaches the tool to
        *recognize* a license text, not to *approve* its use in a project.
-   **Examples**:
    -   `assets/patterns/Approved/Apache-2.0/<variant>.txt`.
    -   `assets/patterns/Restricted/GPL-2.0/<variant>.txt`.

### 3.7 License Match

-   **Definition**: A single license or copyright detection produced by
    classifying a file (or one chunk of a multi-license notice file).
-   **Conceptual properties**:
    -   Records `SPDXID`, `MatchType`, `PatternName`, 1-indexed `StartLine` /
        `EndLine`, and matched text bytes (expanded backwards in source comments
        to include adjacent copyright lines).
    -   Only non-`Copyright`, non-underscore-prefixed matches count as project
        licenses.
-   **What a License Match is NOT**:
    -   Not automatically a compliance failure; validation checks each match
        against default-approved categories and License Allowlists.
-   **Examples**:
    -   A `BSD-3-Clause` match across lines 1-28 of `LICENSE`.

### 3.8 License Allowlist

-   **Definition**: A bug-tracked configuration entry under
    `assets/configs/allowed_licenses/<Category>/<SPDXID>/<project>.json`
    permitting a non-default-approved license for listed file or Project paths.
-   **Conceptual properties**:
    -   Scoped strictly to `(SPDXID, path)` so approving a license in one
        project never approves it repo-wide.
    -   Requires an approved OSRB bug ID (Buganizer component `1477857`, never
        a general feature or bringup bug) and a description reflecting OSRB
        approval.
    -   The directory path `<Category>/<SPDXID>` also records the license's
        canonical category for CLI mutators (`allowlist add`).
-   **What a License Allowlist is NOT**:
    -   Not a Policy Exception; the license text is recognized and declared, and
        the allowlist records legal approval to use that license category there.
-   **Examples**:
    -   Allowing `MPL-2.0` under a specific third-party directory with an OSRB
        bug number.

### 3.9 Policy Exception

-   **Definition**: A bug-tracked configuration entry under
    `assets/configs/policy_exceptions/<CheckName>/<project>.json` waiving a
    named compliance check for listed paths.
-   **Conceptual properties**:
    -   File-scoped checks (`AllLicenseTextsMustBeRecognized`,
        `AllFuchsiaAuthorSourceFilesMustHaveCopyrightHeaders`) match individual
        file paths; project-scoped checks (`AllProjectsMustHaveALicense`,
        `AllProjectsMustHaveAReadme`) match project root paths.
    -   Requires a tracking bug and explanation (except baseline configs).
-   **What a Policy Exception is NOT**:
    -   Not a Skip Rule; the project/file still participates in discovery and
        all other checks remain enforced.
-   **Examples**:
    -   Waiving `AllProjectsMustHaveALicense` for a third-party directory that
        upstream ships without a license file.

### 3.10 Compliance Error

-   **Definition**: A structured violation produced when a Project or file fails
    a compliance rule during validation or target verification.
-   **Conceptual properties**:
    -   Carries `CheckName`, optional `LicenseID`, `Project`, `FilePath`,
        1-indexed `StartLine` / `EndLine`, human-actionable `Issue` text, and
        optional `Replacements` for automated fixes.
    -   Rendered to human-readable stderr by `ConsoleErrorReporter` or to JSON
        `Finding` objects by `FindingsReporter` for SHAC/Gerrit annotations.
-   **What a Compliance Error is NOT**:
    -   Not a fatal process/IO error (such as an unreadable workspace or
        malformed JSON config).
-   **Examples**:
    -   `AllFuchsiaAuthorSourceFilesMustHaveCopyrightHeaders` on a new `.go`
        file with a full-file header replacement attached.

### 3.11 Asset Overlay

-   **Definition**: A self-contained `assets/` directory belonging to a
    repository (public `tools/check-licenses/assets` or a companion
    `vendor/<name>/tools/check-licenses/assets`) merged during config assembly.
-   **Conceptual properties**:
    -   Mirrors the same subdirectory convention (`configs/`, `patterns/`,
        `readmes/`).
    -   Merged in order listed in `config.json`; missing optional overlays are
        skipped so public checkouts work without private repositories.
    -   Mutating commands (`allowlist add`, `policy add`, `fix`, `project
        update`) route writes to the matching overlay so private paths never
        leak into public `fuchsia.git`.
-   **What an Asset Overlay is NOT**:
    -   Not a separate copy of the Go binary or pipeline logic.
-   **Examples**:
    -   Public `//tools/check-licenses/assets/`.
    -   A vendor repository's `vendor/<name>/tools/check-licenses/assets/`.

## 4. How the Eleven Concepts Fit Together

1.  Config assembly reads `config.json` and merges each **Asset Overlay** into
    unified **Skip Rules**, **Barriers**, **License Allowlists**,
    **Policy Exceptions**, **Virtual READMEs**, and **License Pattern** paths.
2.  Discovery walks the workspace while filtering out **Skip Rules**.
3.  Boundary grouping partitions paths into **Projects** at **Barriers** and
    **Metadata Sources** (preferring **Virtual READMEs** over in-place files).
4.  Pruning optionally restricts the set of **Projects** to a GN target's
    transitive files or an incremental target file list.
5.  Classification scans license files and leading source comments against
    **License Patterns** to produce **License Matches**.
6.  Validation evaluates each **Project** and file against policy rules,
    consulting **License Allowlists** and **Policy Exceptions**, and emits
    **Compliance Errors** for rendering into stderr, JSON findings, notices,
    SPDX documents, or automatic remediations.
