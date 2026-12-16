# `readme_fuchsia` Ontology & Conceptual Model

`readme_fuchsia` parses, validates, edits, and formats `README.fuchsia` files
across the Fuchsia tree. This document defines its core **conceptual ontology**
across eight primary concepts: **Metadata File**, **Project Block**,
**Directive**, **Alias**, **Unknown Field**, **Finding**, **Virtual README**,
and **Project Root**.

These definitions capture the enduring domain model independent of how Go
structs, CLI flags, or build integrations are implemented at any point in time.
For how the current codebase wires these concepts, see
[System Architecture](architecture.md).

## 1. Conceptual Integrity Principle

-   **Concepts outlive implementations**: Reflection mechanics, CLI flag sets,
    and validation hooks will evolve over time. Implementation details may
    change freely as long as the domain concepts defined here keep unambiguous
    meaning.
-   **Explicit evolution and coherence**: When a core concept or invariant
    genuinely changes, update this document first, then audit
    [`architecture.md`](architecture.md), [`users/cli.md`](users/cli.md),
    `README.fuchsia.template`, and downstream consumers (`check-licenses` and
    SHAC) for coherence.

## 2. Core Ontology at a Glance

-   **Metadata File**: A single plain-text `README.fuchsia` file recording
    provenance, security criticality, and licensing metadata for one or more
    projects.
-   **Project Block**: One self-contained project entry inside a Metadata File.
    Single-project files hold one block; multi-project files separate blocks
    with the standard dependency divider line.
-   **Directive**: A schema-defined `Key: Value` field inside a Project Block
    (scalar text, delimited list, or indented multiline text) whose canonical
    key and ordering are defined by the schema.
-   **Alias**: A recognized alternate spelling for a canonical Directive
    accepted during parsing and field lookups and rewritten to its canonical key
    on formatting.
-   **Unknown Field**: A `Key: Value` entry outside any multiline Directive
    whose key is neither a recognized Directive (or Alias) nor a legacy ignored
    key. Preserved losslessly during formatting, rejected by strict validation.
-   **Finding**: A structured validation diagnostic tied to a file path and
    1-indexed line span, carrying severity, an actionable message, and optional
    replacement lines for automated static-analysis consumers.
-   **Virtual README**: A Metadata File stored outside the governed directory
    (under centralized `assets/readmes/<logical-path>/` trees) for prebuilt or
    external directories that cannot carry an in-place `README.fuchsia`.
-   **Project Root**: The physical directory on disk governed by a Project
    Block, used to verify relative `License File`, `Non-License File`, and
    sub-project `Location` paths.

## 3. Core Concepts in Detail

### 3.1 Metadata File

-   **Definition**: A plain-text file named `README.fuchsia` describing third-
    party (or explicitly marked `First Party: yes`) code in the Fuchsia
    repository.
-   **Conceptual properties**:
    -   Contains an ordered sequence of one or more **Project Blocks**.
    -   Accepts `#` comment lines, blank separator lines, and legacy ignored
        keys on input outside multiline Directives; `Parse` skips them so
        `Format` strips them from formatted output.
    -   Recognized Directives and `UnknownFields` round-trip deterministically
        through `Parse` and `Format` into a canonical key order and whitespace
        layout.
-   **What a Metadata File is NOT**:
    -   Not a Markdown document or human README (`README.md`).
    -   Not a build file (`BUILD.gn` / `BUILD.bazel`) or SPDX output artifact.
-   **Examples**:
    -   `third_party/zlib/README.fuchsia` (in-place single-project file).
    -   `tools/check-licenses/assets/readmes/prebuilt/.../README.fuchsia` (a
        Virtual README covering a prebuilt package).

### 3.2 Project Block

-   **Definition**: One project metadata entry within a Metadata File.
-   **Conceptual properties**:
    -   Indexed sequentially starting at `0`; block `0` describes the primary
        project at the file's Project Root.
    -   Additional blocks (`index > 0`) are separated by
        `-------------------- DEPENDENCY DIVIDER --------------------` and must
        declare a relative `Location` identifying their sub-project directory.
    -   Carries a `BlockSpan` (1-indexed start and end lines) so diagnostics
        can point to the exact failing block even when a required Directive is
        missing.
-   **What a Project Block is NOT**:
    -   Not a separate file on disk.
    -   Not an arbitrary section header inside a multiline `Description`.
-   **Examples**:
    -   Block `0` describing a parent library at `third_party/foo`, followed by
        Block `1` with `Location: vendor/bar` describing a vendored sub-project.

### 3.3 Directive

-   **Definition**: A schema-defined metadata field written as `Key: Value`
    (or `Key:` followed by indented continuation lines for multiline fields).
-   **Conceptual properties**:
    -   **Typed cardinality**:
        -   *Scalar*: Single value (e.g., `Name`, `URL`, `Revision`,
            `Security Critical`, `First Party`, `Location`).
        -   *List*: Delimited collection deduplicated and sorted canonically
            (e.g., `License`, `License File`, `Generated Notice File`,
            `Non-License File`).
        -   *Multiline*: Free-form prose spanning multiple indented lines
            (`Description`, `Local Modifications`, `Deprecated`).
    -   **Canonical ordering**: Directives have a single canonical print order
        enforced by the formatter.
    -   **Line-span tracking**: Parsed Directives (and individual list elements)
        record 1-indexed line spans for precise validation reporting.
-   **What a Directive is NOT**:
    -   Not an arbitrary `Key: Value` line inside an active multiline field
        (continuation text inside `Description:` is content, not a new
        Directive, unless it matches a known root Directive).
-   **Examples**:
    -   `Security Critical: yes`
    -   `License: Apache-2.0, MIT`
    -   `License File: LICENSE`

### 3.4 Alias

-   **Definition**: A secondary directive key accepted by the parser and field
    accessors as equivalent to a canonical Directive.
-   **Conceptual properties**:
    -   Provides backwards compatibility when directive spelling is standardized
        without breaking existing files.
    -   Always normalizes to the canonical (primary) Directive key when
        formatted.
-   **What an Alias is NOT**:
    -   Not an Unknown Field and not a legacy ignored key (its value is
        preserved and mapped onto the canonical field).
-   **Examples**:
    -   `Modifications` -> canonical `Local Modifications`.
    -   `Upstream revision` -> canonical `Upstream Revision`.

### 3.5 Unknown Field

-   **Definition**: A `Key: Value` line encountered outside a multiline
    Directive whose key is not a recognized Directive, Alias, or explicitly
    ignored legacy key.
-   **Conceptual properties**:
    -   Captured verbatim (`Key`, `Value`, `LineSpan`) during parsing so
        `Format` never destroys unrecognized user data.
    -   Flagged as an error during strict `Validate` so typos and unsupported
        directives fail fast in SHAC and `fx readme_fuchsia validate`.
-   **What an Unknown Field is NOT**:
    -   Not a legacy ignored directive (`License Type`, `License File URL`,
        `License Reference`, `Non-License File Explanation`, `Notes`,
        `Source File`), which the parser silently skips for historical
        compatibility.
-   **Examples**:
    -   An unrecognized directive such as `Maintainer: team@example.com` or
        `Custom Tag: experimental`.

### 3.6 Finding

-   **Definition**: A structured validation diagnostic implementing Go's `error`
    interface and serializing to JSON for static-analysis tools.
-   **Conceptual properties**:
    -   Carries `FilePath`, 1-indexed line/column coordinates, `Level`,
        human-actionable `Message` (linking to public metadata documentation and
        remediation commands), and optional `Replacements` for one-click fixes
        (such as replacing `Security Critical: false` with
        `Security Critical: no`).
-   **What a Finding is NOT**:
    -   Not an unstructured log line or a fatal I/O error (like an unreadable
        file path).
-   **Examples**:
    -   A line-4 error on `Security Critical: false` proposing replacement
        `Security Critical: no`.

### 3.7 Virtual README

-   **Definition**: A Metadata File stored under a centralized
    `tools/check-licenses/assets/readmes/<logical-path>/` directory (public or
    vendor overlay) rather than inside `<logical-path>/` itself.
-   **Conceptual properties**:
    -   Maps to a logical repository path (`<logical-path>`) for checking
        `License File` paths, `Non-License File` paths, and policy exceptions.
    -   May co-locate `Generated Notice File` artifacts alongside the Virtual
        README itself when the governed prebuilt directory is read-only or
        externally populated.
-   **What a Virtual README is NOT**:
    -   Not a distinct file format; it uses the exact same syntax and schema as
        an in-place Metadata File.

### 3.8 Project Root

-   **Definition**: The physical filesystem directory governed by a Project
    Block.
-   **Conceptual properties**:
    -   For an in-place Metadata File, block `0`'s Project Root is the directory
        containing `README.fuchsia`.
    -   For a Virtual README, block `0`'s Project Root resolves to
        `<FUCHSIA_DIR>/<logical-path>` (or an explicit `--project-root`
        override).
    -   For sub-project blocks (`index > 0`), the effective Project Root is
        `<block-0-root>/<Location>`.
-   **What a Project Root is NOT**:
    -   Not always identical to `filepath.Dir(readme.FilePath)` (Virtual READMEs
        and sub-project blocks diverge from the file's physical directory).

## 4. How the Eight Concepts Fit Together

1.  A **Metadata File** on disk (in-place or **Virtual README**) is parsed into
    one or more **Project Blocks**.
2.  Each **Project Block** populates schema-defined **Directives** (normalizing
    any **Aliases**) while preserving unrecognized entries as
    **Unknown Fields**.
3.  Formatting serializes every **Project Block** back to canonical text order
    without losing **Unknown Fields**.
4.  Validation resolves each block's **Project Root**, verifies required
    **Directives**, rejects **Unknown Fields**, checks referenced files on
    disk, and emits structured **Findings** for humans and SHAC.
