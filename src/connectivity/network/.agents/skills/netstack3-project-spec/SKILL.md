---
name: netstack3-project-spec
description: >
  Authors, refines, and validates Netstack3 project specifications under
  src/connectivity/network/netstack3/docs/project-specs/. Use when tasked with
  drafting a new Netstack3 project specification, revising a spec from review
  feedback, or updating a spec when design assumptions change during
  implementation. Don't use for trivial one-CL bug fixes, updating top-level
  Netstack3 docs in src/connectivity/network/netstack3/docs/, or reviewing
  code diffs (use netstack3-review instead).
---

# Writing Netstack3 project specifications

Produce concise, technically verified design specifications in
`src/connectivity/network/netstack3/docs/project-specs/` so human engineers can
review and lock down the architecture, APIs, and trade-offs before
implementation begins.

Follow the canonical structure, lifecycle rules, and template in
[`project-specs/README.md`]. Do not write production implementation code during
specification authoring unless the user explicitly asks for a prototype to test
feasibility.

## Step 1: Check prerequisites and scope

1.  **Confirm a tracking bug:** Every project specification must reference a
    tracking bug in `https://fxbug.dev/<id>` form. If the user did not supply a
    bug, ask for it before finalizing the document.
2.  **Verify a spec is warranted:** Check the criteria in
    [`project-specs/README.md`]. If the request is a localized single-CL fix
    with no API, lock-ordering, or external behavior trade-offs, flag that to
    the user and ask whether they still want a specification.

## Step 2: Research before asking or drafting

Ground every claim in the actual repository and primary sources before writing:

1.  **Read the tracking bug and requirements:** Review the bug description,
    comments, and any linked RFCs, standards, or related bugs.
2.  **Review Netstack3 design tenets:** Consult [`netstack3-docs`] and check
    [`docs/README.md`] to read the relevant top-level Netstack3 docs under
    `src/connectivity/network/netstack3/docs/` (such as [`CORE_BINDINGS.md`],
    [`TENETS_AND_DESIGN_DECISIONS.md`], and [`CORE_EXPORTS.md`], plus any other
    docs relevant to the feature).
3.  **Inspect the codebase:**
    - Locate the affected Core sub-crates under
      `src/connectivity/network/netstack3/core/` and Bindings modules under
      `src/connectivity/network/netstack3/src/`.
    - Inspect [`lock_ordering.rs`] to verify existing lock levels, multitree
      branches, and contention hierarchy.
    - Inspect relevant FIDL definitions under `sdk/fidl/` or
      `src/connectivity/network/netstack3/fidl/`.
    - Check `BUILD.bazel` files to verify crate dependencies and visibility.
    - Never guess or invent crate names, trait signatures, FIDL types, lock
      levels, or RFC section numbers.

## Step 3: Clarify ambiguities upfront

After completing Step 2, check for genuine ambiguities that cannot be answered
from the bug or codebase (for example, product scope, backwards compatibility
requirements, POSIX vs. Linux divergence, or major architectural forks).

- Ask concise, grouped questions before drafting.
- Propose concrete options and state your recommendation for each question
  rather than asking open-ended questions.
- Do not ask questions whose answers can be discovered by reading the codebase
  or referenced RFCs.
- For secondary questions that need broader team input in Gerrit, record them in
  a temporary `## Open Questions` section in the draft and resolve them before
  the specification lands.

## Step 4: Draft the specification

Create a new Markdown file under
`src/connectivity/network/netstack3/docs/project-specs/` following the naming
convention, section structure, and template in [`project-specs/README.md`].

- Set `Date` to today (`YYYY-MM-DD`) and `Status` to `Approved`.
- When writing the `Testing` section, map test coverage to Netstack3's testing
  tiers in [`netstack3-unit-tests`] and [`netstack3-integration-tests`].

## Step 5: Self-review and validate

Before handing the specification to the developer, review the draft critically
(or run a fresh-context review pass) against this checklist:

- [ ] Every cited crate, module, trait, FIDL type, lock level, and RFC section
  is verified against the checkout or primary source (or explicitly marked as
  newly introduced).
- [ ] The design complies with Netstack3 tenets: Core/Bindings split,
  `#![no_std]` Core, static typing and witness types, IP-generic design,
  `netstack3_sync` locks (not `std::sync`), and no panics on untrusted input.
- [ ] The specification follows all naming, metadata, section, and length rules
  in [`project-specs/README.md`].
- [ ] `Bug` uses `https://fxbug.dev/<id>`, rustdoc links use
  `https://fuchsia-docs.firebaseapp.com/rust/...` where appropriate, and the
  document contains no internal-only links or restricted terms.
- [ ] Run `fx lint` and manually verify Markdown links and formatting before
  presenting the specification for review.

## Step 6: Revising and updating specs

- **During Gerrit review:** Apply reviewer feedback directly to the relevant
  sections, capture newly raised trade-offs under `Decisions`, and resolve and
  remove any `Open Questions` section before the specification lands.
- **During implementation:** If coding reveals a flaw or constraint that forces
  a design change, update the specification alongside or ahead of the diverging
  code CL, documenting the rationale under `Decisions`.
- **On completion:** Update `Status` to `Implemented` (or `Superseded` /
  `Abandoned` if dropped) and note any top-level Netstack3 docs under
  `src/connectivity/network/netstack3/docs/` that should be updated to reflect
  lasting changes.

[`CORE_BINDINGS.md`]: ../../../netstack3/docs/CORE_BINDINGS.md
[`CORE_EXPORTS.md`]: ../../../netstack3/docs/CORE_EXPORTS.md
[`TENETS_AND_DESIGN_DECISIONS.md`]: ../../../netstack3/docs/TENETS_AND_DESIGN_DECISIONS.md
[`docs/README.md`]: ../../../netstack3/docs/README.md
[`lock_ordering.rs`]: ../../../netstack3/core/src/lock_ordering.rs
[`netstack3-docs`]: ../netstack3-docs/SKILL.md
[`netstack3-integration-tests`]: ../netstack3-integration-tests/SKILL.md
[`netstack3-unit-tests`]: ../netstack3-unit-tests/SKILL.md
[`project-specs/README.md`]: ../../../netstack3/docs/project-specs/README.md
