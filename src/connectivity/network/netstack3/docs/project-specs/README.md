# Netstack3 Project Specifications

This directory holds point-in-time design specifications for Netstack3 projects
developed with a spec-driven workflow. The goal is to align humans and AI agents
on requirements, APIs, external behavior, and design trade-offs before writing
implementation code.

For up-to-date architecture documentation of Netstack3, see the parent
[`docs/`](../README.md) directory.

## Workflow

1. **Draft the specification.** Write the initial project specification, either
   by hand or with an AI Agent using the [`netstack3-project-spec`] skill.
2. **Review and iterate.** Upload the draft specification to Gerrit and refine
   it with human reviewers until consensus is reached. Unresolved questions
   during review can live in a temporary `Open Questions` section, which must
   be resolved and removed before landing. Once approved in Gerrit, land the
   specification.
3. **Implement against the specification.** Once the specification lands, start
   implementation in small, independently reviewable CLs that follow the
   specification and its testing plan. Each associated CL should include a
   `Spec:` tag in its commit message with the specification's filename (for
   example, `Spec: ipv6_pmtu_discovery.md`).
4. **Prevent drift and close out.** If the design must change during
   implementation, update the specification alongside (or ahead of) the
   diverging code CL rather than letting code silently contradict the
   specification. When the project is complete, update `Status` to
   `Implemented` and graduate any lasting architectural changes into the
   top-level Netstack3 docs in [`../`](../README.md).

## When to Write a Project Spec

Write a project specification when a project:

- Implements a new protocol, RFC, or major feature.
- Spans multiple CLs or crosses crate/layer boundaries (FIDL, Core, Bindings).
- Changes FIDL APIs, `CoreApi`, context traits, or lock ordering.
- Alters externally observable behavior (wire format, POSIX/socket semantics,
  or diagnostics) or involves non-obvious design trade-offs.

Skip a specification for localized bug fixes, straightforward refactors,
test-only additions, or small single-CL changes whose full rationale fits
cleanly in a commit message.

## Naming

Use concise, lowercase `snake_case` filenames (for example,
`ipv6_pmtu_discovery.md`) to match repository conventions and avoid merge
conflicts between concurrent specifications.

## Lifecycle

- **Status values:**
  - `Approved`: Approved and ready for (or actively in) implementation. New
    specifications start as `Approved` so the status does not need to change
    between Gerrit review and landing.
  - `Implemented`: Implementation is complete.
  - `Superseded`: Replaced by a newer specification (link to the replacement).
  - `Abandoned`: Work was not pursued.
- **Point-in-time record:** Once marked `Implemented`, a specification serves as
  a historical record of what was built and why key decisions were made. Future
  contributors and agents should treat the codebase and the top-level Netstack3
  docs in [`../`](../README.md) as the source of truth for current behavior.

## Specification Structure

Every specification must include the sections below. Keep prose concise and
high-signal: focus on concepts, boundaries, invariants, and trade-offs rather
than line-by-line code listings.

- **Metadata (`Date`, `Bug`, `Status`):**
  - `Date`: `YYYY-MM-DD` when the specification was originally uploaded.
  - `Bug`: Tracking bug URL (`https://fxbug.dev/<id>`). Every specification must
    have a tracking bug.
  - `Status`: One of `Approved`, `Implemented`, `Superseded`, or `Abandoned`.
- **Description:** One short paragraph explaining the project, the problem it
  solves, and why the changes are being made.
- **Non-goals:** A brief bulleted list of explicitly excluded features,
  refactors, or edge cases.
- **Background (optional):** Relevant context reviewers need before reading the
  proposal (for example, summarizing crucial requirements from an RFC or
  existing stack constraints). Omit or keep to one paragraph for simple
  projects; 2-3 paragraphs should suffice for most projects. Do not exceed 5
  paragraphs, reserving that length for complex projects.
- **Definitions (optional):** Key terms, concepts, or acronyms that need to be
  defined for this specification. Omit if no new or domain-specific terms need
  clarification.
- **Proposal:** High-level explanation of the changes, with ASCII or Mermaid
  diagrams where helpful. Explicitly include all six subsections below, writing
  `No changes.` for unaffected areas rather than omitting them so reviewers can
  verify each boundary was audited:
  1. **FIDL APIs**: Additions or modifications to FIDL protocols, types, error
     semantics, and backwards compatibility.
  2. **Core APIs**: Changes to `CoreApi`, exported types in `netstack3_core`,
     and Core sub-crate boundaries.
  3. **Lock ordering**: New locks, new `LockAfter` edges in
     `core/src/lock_ordering.rs`, and lock contention ordering.
  4. **External behavior**: Observable changes on the wire, to applications
     (POSIX/socket semantics), or in diagnostics/Inspect.
  5. **Context traits**: Changes to Core `*Context` traits, Bindings
     `*BindingsTypes` / `*BindingsContext` traits, timers, or `EventContext`
     state-delta events.
  6. **New dependencies**: New crate edges within Core/Bindings or new external
     dependencies, respecting Core's `#![no_std]` and platform-agnostic
     boundary.
- **Decisions:** Key decision points of the proposal (algorithms, data
  structures, API shapes, lock placement, dependencies, etc.). For each
  decision, state the alternatives considered, their trade-offs, and why the
  selected approach was chosen.
- **Testing:** Concrete verification plan and acceptance criteria mapping key
  behaviors, invariants, and edge cases to Netstack3's testing tiers (Core
  inline unit tests, Core functional tests, Bindings/netemul integration and
  FIDL tests, and loom or benchmarks where relevant).

## Template

```markdown
# <Project Title>

- **Date:** YYYY-MM-DD
- **Bug:** https://fxbug.dev/<id>
- **Status:** Approved

## Description

<!-- One short paragraph: what the project is, what problem it solves, and why
the changes are being made. -->

## Non-goals

<!-- Explicit boundaries: what this project intentionally does NOT change or
implement. -->

- ...

## Background

<!-- Optional. Concise context reviewers need (e.g., crucial RFC details).
Typically 2-3 paragraphs; do not exceed 5 paragraphs. Omit if unnecessary. -->

## Definitions

<!-- Optional. Define key terms, concepts, or acronyms used in this
specification. Omit if unnecessary. -->

- **<Term>:** ...

## Proposal

<!-- High-level overview of the design, affected crates/modules, and data or
control flow. Include ASCII or Mermaid diagrams where helpful. -->

### FIDL APIs

<!-- Protocol/type additions or changes and compatibility impact, or "No
changes." -->

### Core APIs

<!-- Changes to CoreApi handles, netstack3_core exports, and sub-crate
boundaries, or "No changes." -->

### Lock ordering

<!-- New locks, new edges in core/src/lock_ordering.rs, and contention
analysis, or "No changes." -->

### External behavior

<!-- Changes observable on the wire, by applications (POSIX/socket behavior),
or via diagnostics/Inspect, or "No changes." -->

### Context traits

<!-- New or modified *Context, *BindingsTypes, *BindingsContext, timer, or
EventContext traits, or "No changes." -->

### New dependencies

<!-- New internal crate dependencies or third-party crates, or "No changes." -->

## Decisions

### <Decision 1: e.g., Data structure / Algorithm / API shape>

- **Selected approach:** ...
- **Alternatives considered:** ...
- **Trade-offs and rationale:** ...

## Testing

<!-- Key scenarios, invariants, and edge cases to verify, mapped to testing
tiers (Core inline unit tests, Core functional tests with #[ip_test(I)],
netemul integration/FIDL tests, loom/benchmarks if applicable). -->
```

[`netstack3-project-spec`]: ../../../.agents/skills/netstack3-project-spec/SKILL.md
