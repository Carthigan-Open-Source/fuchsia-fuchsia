---
min_risk: high
---

# Risk Classification for /docs/contribute/governance/rfcs

This directory contains governing documents for the Fuchsia project, including
RFCs, RFC process documentation, templates, and metadata indexes. These files
establish project-wide technical decisions, policies, constraints on future
development, system architecture, and delegated authority.

## Why Changes Here Are High Risk

All documents in this directory are governed by the
[Fuchsia RFC process][rfc-process] and must not be changed as ordinary
documentation edits:

- **New RFCs** must go through full RFC-process socialization, stakeholder
  review, facilitator oversight, and acceptance by the
  [Fuchsia Eng Council][eng-council], which assigns the RFC number and approves
  landing.
- **Updates to existing RFCs** are governed by the
  [RFC amendment rules][rfc-amend]: only clarifications on already-approved
  decisions, mechanical amendments, or minor design refinements captured with
  rationale may amend an existing RFC. Significant design changes require a new
  RFC.
- **Process, template, and index files** (`rfc_process.md`, `README.md`,
  `create_rfc.md`, `best_practices.md`, `TEMPLATE.md`, `_rfcs.yaml`,
  `_rfc_areas.yaml`, `_eng_council.yaml`, `_toc.yaml`, and `RISK.md`) define or
  record the governance process itself and require careful `OWNERS` and Eng
  Council review.

## Review Requirements

Consistent with the [root risk classification policy][root-risk], all changes
in `docs/contribute/governance/rfcs/` are **High risk** (`min_risk: high`).
They require `Code-Review=+2` from at least two human reviewers, including
`OWNERS` coverage, in addition to RFC-process approval where applicable.

[eng-council]: /docs/contribute/governance/eng_council.md
[rfc-amend]: /docs/contribute/governance/rfcs/rfc_process.md#process-to-amend-rfcs
[rfc-process]: /docs/contribute/governance/rfcs/rfc_process.md
[root-risk]: /RISK.md
