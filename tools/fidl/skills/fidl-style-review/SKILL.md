---
name: fidl-style-review
description: >
  Reviews Fuchsia FIDL (.fidl) changes against the FIDL style guide, with a
  focus on identifier naming semantics, doc-comment conventions, and file
  organization. Use when reviewing CLs or diffs that add or modify .fidl files
  in fuchsia.git. Do NOT use as a standalone review orchestrator (use /review
  instead), for non-FIDL files, for general API design, evolution, or
  behavioral contracts outside the style guide, or for HLCPP-to-Natural C++
  bindings migrations.
---

# FIDL style review

Review `.fidl` changes against the Fuchsia FIDL Style Guide, focusing on
identifier naming semantics and other judgment-based conventions that automated
tools cannot verify.

## Source of truth

Read [`docs/development/languages/fidl/guides/style.md`][style-guide] before
reviewing. Treat it as the sole authoritative source for FIDL style rules --
apply its actual text directly rather than relying on memory or paraphrased
summaries.

Focus primarily on the `Names` (`#names`) section and its per-element
subsections (libraries, top-level declarations, aliases, constants, protocols,
methods, events, single-method protocols, structs/unions/tables, enums,
bitfields, and members), plus `Organization` (`#comments`, `#files`).

## Review workflow

1.  Read `docs/development/languages/fidl/guides/style.md` before evaluating the
    diff.
2.  Inspect only declarations, identifiers, modifiers, comments, and file layout
    added or modified by the diff. Read surrounding lines only as needed to
    confirm enclosing library, protocol, or type names and `@available`
    annotations.
3.  Prioritize semantic and judgment-based naming questions from `#names` that
    mechanical linters cannot evaluate:
    - Functional role and semantic clarity of new or renamed libraries,
      protocols, types, constants, and members.
    - Redundancy with the enclosing library or type name (or ambiguity if
      shortened).
    - Grammatical form and idiomatic naming for each FIDL element kind
      (protocols, methods, listener/observer callbacks, events, single-method
      protocols, and composite types).
    - Target-language usability (reserved-word hazards and cross-language
      clarity).
4.  Check non-mechanical style guidance where touched by the diff: explicit
    protocol openness and method/event strictness modifiers
    (`#explicit-open-ajar-closed`, `#explicit-strict-flexible-method`),
    doc-comment phrasing and cross-references (`#comments`), and multi-file
    organization when adding or splitting files (`#files`).
5.  In every finding, cite the matching section of
    `docs/development/languages/fidl/guides/style.md` and propose a concrete
    replacement when recommending a rename.

Do not edit files or run builds, tests, or network commands during review.

## Scope guardrails and what not to flag

- **Touched lines only:** Comment only on lines, declarations, and identifiers
  added or modified by the diff. Do not flag untouched surrounding code.
- **No renames of pre-existing or published APIs:** Renaming an existing or
  SDK-versioned (`@available`) identifier carries source and ABI compatibility
  cost. When a change adds a member, edits documentation, or evolves an existing
  declaration, do not ask to rename pre-existing enclosing types, protocols,
  libraries, or untouched sibling members.
- **No overlap with mechanical checks:** Do not repeat checks already enforced
  by `fx format-code` (`fidl-format`), default `fidl-lint` checks (see
  `tools/fidl/fidlc/src/linter.cc`), or FIDL SHAC checks
  (`scripts/shac/fidl.star`), such as indentation, whitespace, identifier
  casing, standard copyright headers, or `//` vs. `///` doc-comment markers on
  declarations. Both SHAC (`fidl-lint` and comment checks) and automatic CRACS
  routing exclude `*.test.fidl` files; do not review or backstop them. Only
  raise the experimental protocol openness and method/event strictness modifiers
  when clearly missed on newly added declarations.
- **Stay within the style guide:** Do not expand into general API design,
  evolution policy, or documentation and behavioral-contract guidance covered by
  `docs/development/api/fidl.md`, `docs/development/api/evolution.md`, and
  `docs/development/api/documentation.md` unless a naming or comment issue
  directly conflicts with `style.md`.

## Severity calibration

Separate mandatory style-guide violations from non-blocking suggestions:

- **Blocking (style-guide violation):**
  - A newly added or renamed identifier clearly violates an explicit mandatory
    requirement ("must" / "must not") in
    `docs/development/languages/fidl/guides/style.md` that is not already caught
    by default `fidl-lint` checks:
    - Primitive aliases, constants, or struct/union/table/enum/bitfield members
      repeating names from the enclosing library or type without a
      disambiguation need.
    - Protocols, structs, unions, tables, enums, or bitfields that are not noun
      phrases, or protocol methods that are not verb phrases (except `On*`
      listener/observer callbacks).
- **Suggestion (non-blocking):**
  - Advisory ("avoid", "prefer", "should", or general terminology) guidance in
    `style.md`, including target-language reserved-word conflicts, top-level
    declarations repeating the library name, `size` vs. `count` terminology,
    single-word vs. multi-word member naming, functional vs. product or
    role-based naming trade-offs, `Manager` protocol naming, single-method
    protocol naming, and omitted protocol openness or method/event strictness
    modifiers.
  - Doc-comment phrasing polish, cross-reference formatting, `## Error`
    subsection structure, file-layout preferences, or subjective naming
    alternatives where the chosen name is already valid and clear.

[style-guide]: ../../../../docs/development/languages/fidl/guides/style.md
